//! Snapshot construction for Hysteria2 listeners.
//!
//! Ownership stays in [`crate::native_proxy_supervisor::is_native_endpoint`]; this
//! module turns one already-owned endpoint into a listener and rejects metadata that
//! would publish an unserviceable certificate or masquerade target.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use xp_proxy_core::{
    Hysteria2BandwidthSnapshot, Hysteria2CongestionSnapshot, Hysteria2HopRangeSnapshot,
    Hysteria2MasqueradeSnapshot, ListenerSnapshot,
};

use crate::protocol::{Hysteria2EndpointMeta, Hysteria2MasqueradeMode, Hysteria2TlsMode};

/// Shared certificate directory readable by the `xp-proxy` service user.
pub(crate) const TLS_ROOT: &str = "/var/lib/xp-hysteria2-tls";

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

/// Publishes the selected certificate into the endpoint directory.
///
/// Missing certificate material is an endpoint-local failure: the caller logs it and
/// keeps the rest of the native snapshot, so VLESS/SS2022 service is not gated by a
/// degraded Hysteria2 endpoint.
pub(crate) fn provision_certificate(endpoint: &crate::domain::Endpoint) -> anyhow::Result<()> {
    let data_dir = std::env::var_os("XP_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/xp/data"));
    provision_certificate_at(endpoint, &data_dir, Path::new(TLS_ROOT))
}

fn provision_certificate_at(
    endpoint: &crate::domain::Endpoint,
    data_dir: &Path,
    tls_root: &Path,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let meta: Hysteria2EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|error| {
            anyhow::anyhow!(
                "hysteria2 endpoint {} has invalid metadata: {error}",
                endpoint.endpoint_id
            )
        })?;
    let (cert, key) = match meta.tls_mode {
        Hysteria2TlsMode::Managed => {
            let source = data_dir.join("vless-https-canary");
            (
                fs::read(source.join("cert.pem")).context("read managed canary certificate")?,
                fs::read(source.join("key.pem")).context("read managed canary key")?,
            )
        }
        Hysteria2TlsMode::SelfSigned => {
            let cert = meta
                .cert_pem
                .context("missing self-signed certificate")?
                .into_bytes();
            let key = crate::protocol::Hysteria2LocalKey::load_existing(data_dir)
                .context("missing node-local self-signed key")?;
            let key = std::fs::read(key.key_path()).context("read stable self-signed key")?;
            (cert, key)
        }
    };
    let directory = tls_root.join(&endpoint.endpoint_id);
    match fs::create_dir(&directory) {
        Ok(()) => set_directory_permissions(&directory)?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::ensure!(
                fs::symlink_metadata(&directory)?.is_dir(),
                "invalid TLS directory"
            );
        }
        Err(error) => return Err(error.into()),
    }
    write_private_pem(&directory.join("key.pem"), &key)?;
    write_private_pem(&directory.join("cert.pem"), &cert)?;
    Ok(())
}

#[cfg(unix)]
fn set_directory_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o2750))
}

#[cfg(not(unix))]
fn set_directory_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn write_private_pem(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o777 == 0o640)
        && fs::read(path).is_ok_and(|current| current == bytes)
    {
        return Ok(());
    }
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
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
    fn self_signed_material_is_published_without_a_canary_and_keeps_its_pin() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let material =
            crate::protocol::generate_hysteria2_self_signed("localhost", tmp.path()).unwrap();
        let endpoint = endpoint(serde_json::json!({
            "tls_mode": "self_signed",
            "cert_pem": material.cert_pem,
            "cert_pin_sha256": material.pin_sha256,
        }));
        provision_certificate_at(&endpoint, tmp.path(), tmp.path()).unwrap();
        let directory = tmp.path().join(&endpoint.endpoint_id);
        let key = fs::read(directory.join("key.pem")).unwrap();
        let cert = fs::read(directory.join("cert.pem")).unwrap();
        assert_eq!(cert, material.cert_pem.as_bytes());
        assert_eq!(key, material.key_pem.as_bytes());
        assert_eq!(
            fs::metadata(directory.join("key.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        let ListenerSnapshot::Hysteria2 {
            cert_pin_sha256, ..
        } = build_listener(&endpoint).unwrap()
        else {
            panic!("expected Hysteria2 listener");
        };
        assert_eq!(
            cert_pin_sha256.as_deref(),
            Some(material.pin_sha256.as_str())
        );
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
