//! Native Hysteria2 endpoint probe.

use std::sync::Arc;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};

use super::{
    DEFAULT_REQUEST_TIMEOUT, DEFAULT_TARGETS, EndpointProbeError, PROBE_USER_ID, ProbeOk,
    ProbeTarget,
};
use crate::{
    credentials::derive_hysteria2_password, domain::Endpoint, protocol::Hysteria2EndpointMeta,
};

pub(super) async fn probe_hysteria2(
    _run_id: &str,
    probe_secret: &str,
    node: &crate::domain::Node,
    endpoint: &Endpoint,
) -> Result<ProbeOk, EndpointProbeError> {
    let meta: Hysteria2EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|e| EndpointProbeError::Store {
            message: e.to_string(),
        })?;
    let password = derive_hysteria2_password(probe_secret, PROBE_USER_ID, 0).map_err(|e| {
        EndpointProbeError::Credentials {
            message: e.to_string(),
        }
    })?;
    let server = tokio::net::lookup_host((node.access_host.as_str(), endpoint.port))
        .await
        .map_err(|e| EndpointProbeError::Store {
            message: format!("resolve {}: {e}", node.access_host),
        })?
        .next()
        .ok_or_else(|| EndpointProbeError::Store {
            message: format!("no address for {}", node.access_host),
        })?;
    let client = xp_proxy_core::hysteria2::Client::connect(
        xp_proxy_core::hysteria2::ClientConfig {
            server,
            server_name: node.access_host.clone(),
            cert_pin_sha256: meta.cert_pin_sha256.clone(),
            allow_insecure: false,
            self_test: false,
            obfs_password: meta.obfs_password.clone(),
        },
        &format!("{PROBE_USER_ID}:{password}"),
    )
    .await
    .map_err(|e| EndpointProbeError::Store {
        message: format!("hysteria2 connect: {e}"),
    })?;

    let mut last_error = None;
    for target in DEFAULT_TARGETS {
        match probe_hysteria2_target(&client, target).await {
            Ok(latency_ms) => {
                client.close().await;
                return Ok(ProbeOk {
                    ok: true,
                    latency_ms: Some(latency_ms),
                    target_id: Some(target.id.to_string()),
                    target_url: Some(target.url.to_string()),
                    error: None,
                });
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    client.close().await;
    Err(EndpointProbeError::Store {
        message: last_error.unwrap_or_else(|| "hysteria2 probe had no target".to_string()),
    })
}

async fn probe_hysteria2_target(
    client: &xp_proxy_core::hysteria2::Client,
    target: &ProbeTarget,
) -> Result<u32, EndpointProbeError> {
    let started = Instant::now();
    let url = target
        .url
        .strip_prefix("https://")
        .ok_or_else(|| EndpointProbeError::Store {
            message: format!("unsupported probe URL: {}", target.url),
        })?;
    let (authority, path) = url
        .split_once('/')
        .map(|(authority, path)| (authority, format!("/{path}")))
        .unwrap_or((url, "/".to_string()));
    let (host, port) = split_probe_authority(authority)?;
    let stream = client
        .open_tcp(&format!("{host}:{port}"))
        .await
        .map_err(|e| EndpointProbeError::Store {
            message: format!("hysteria2 tcp: {e}"),
        })?;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| {
        EndpointProbeError::Store {
            message: format!("invalid probe server name {host}: {e}"),
        }
    })?;
    let mut stream =
        connector
            .connect(server_name, stream)
            .await
            .map_err(|e| EndpointProbeError::Store {
                message: format!("probe TLS handshake failed: {e}"),
            })?;
    let request = format!(
        concat!(
            "GET {path} HTTP/1.1\r\n",
            "Host: {host}\r\n",
            "User-Agent: xp-endpoint-probe\r\n",
            "Connection: close\r\n\r\n"
        ),
        path = path,
        host = host
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| EndpointProbeError::Store {
            message: format!("probe request failed: {e}"),
        })?;
    let mut response = Vec::new();
    tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, stream.read_to_end(&mut response))
        .await
        .map_err(|_| EndpointProbeError::Store {
            message: "probe response timed out".to_string(),
        })?
        .map_err(|e| EndpointProbeError::Store {
            message: format!("probe response failed: {e}"),
        })?;
    let status = parse_probe_status(&response).ok_or_else(|| EndpointProbeError::Store {
        message: "probe response had no status line".to_string(),
    })?;
    if status != target.expected_status {
        return Err(EndpointProbeError::Store {
            message: format!(
                "probe expected status {}, got {status}",
                target.expected_status
            ),
        });
    }
    if let Some(prefix) = target.expected_body_prefix {
        let body = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| &response[index + 4..])
            .unwrap_or_default();
        if !body.starts_with(prefix.as_bytes()) {
            return Err(EndpointProbeError::Store {
                message: format!("probe body did not start with {prefix:?}"),
            });
        }
    }
    Ok(started.elapsed().as_millis() as u32)
}

fn split_probe_authority(authority: &str) -> Result<(String, u16), EndpointProbeError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest
            .split_once(']')
            .ok_or_else(|| EndpointProbeError::Store {
                message: format!("invalid probe authority: {authority}"),
            })?;
        let port = rest
            .strip_prefix(':')
            .map(|port| port.parse::<u16>())
            .transpose()
            .map_err(|e| EndpointProbeError::Store {
                message: format!("invalid probe port: {e}"),
            })?
            .unwrap_or(443);
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((
            host.to_string(),
            port.parse::<u16>().map_err(|e| EndpointProbeError::Store {
                message: format!("invalid probe port: {e}"),
            })?,
        )),
        None => Ok((authority.to_string(), 443)),
    }
}

fn parse_probe_status(response: &[u8]) -> Option<u16> {
    let line = response.split(|byte| *byte == b'\n').next()?;
    let mut parts = line.split(|byte| *byte == b' ');
    let _version = parts.next()?;
    std::str::from_utf8(parts.next()?).ok()?.parse().ok()
}
