//! Socket-protected HTTP/1.1 fetch path used in TUN mode to avoid deadlocks (ADR 0057).

use crate::fetch::is_internal_ip;
use anyhow::{Context, Result, bail, ensure};
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use xp_transport::SocketProtector;

const DEFAULT_BOOTSTRAP_DNS: &str = "1.1.1.1:53";

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_once(
    url: &url::Url,
    headers: &[(String, String)],
    max_bytes: usize,
    protector: &dyn SocketProtector,
    dns_upstream: Option<SocketAddr>,
    proxy_server_nameserver: &[String],
    dns_policy: &BTreeMap<String, Vec<String>>,
    default_nameserver: &[String],
    allow_internal: bool,
) -> Result<(u16, Option<String>, Vec<u8>)> {
    let scheme = url.scheme();
    ensure!(
        matches!(scheme, "http" | "https"),
        "subscription url must be http or https"
    );
    let host = url.host_str().context("subscription url has no host")?;
    let bare_host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses = resolve_protected(
        bare_host,
        port,
        protector,
        dns_upstream,
        proxy_server_nameserver,
        dns_policy,
        default_nameserver,
        allow_internal,
    )
    .await
    .context("resolve subscription host")?;
    let tcp = dial_protected(&addresses, protector).await?;
    let authority = if bare_host.contains(':') {
        format!("[{bare_host}]:{port}")
    } else if url.port().is_some() {
        format!("{bare_host}:{port}")
    } else {
        bare_host.to_owned()
    };
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut request = http::Request::builder()
        .method(http::Method::GET)
        .uri(path)
        .header(http::header::HOST, authority)
        .header(http::header::CONNECTION, "close");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let request = request
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .context("build request")?;

    if scheme == "https" {
        let connector = tls_connector()?;
        let server_name = rustls::pki_types::ServerName::try_from(bare_host.to_owned())
            .context("invalid TLS server name")?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .context("TLS handshake failed")?;
        send_http1(TokioIo::new(tls), request, max_bytes).await
    } else {
        send_http1(TokioIo::new(tcp), request, max_bytes).await
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_protected(
    host: &str,
    port: u16,
    protector: &dyn SocketProtector,
    dns_upstream: Option<SocketAddr>,
    proxy_server_nameserver: &[String],
    dns_policy: &BTreeMap<String, Vec<String>>,
    default_nameserver: &[String],
    allow_internal: bool,
) -> Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !allow_internal {
            ensure!(
                !is_internal_ip(ip),
                "subscription url must not target an internal address"
            );
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let mut upstream = dns_upstream.unwrap_or_else(|| {
        DEFAULT_BOOTSTRAP_DNS
            .parse()
            .expect("default bootstrap dns")
    });
    let mut selected = None;
    if let Some((_, servers)) = dns_policy
        .iter()
        .find(|(pattern, _)| crate::dns_plan::domain_matches(pattern, host))
    {
        selected = resolve_server_entries(servers, default_nameserver, protector).await;
    }
    if selected.is_none() {
        selected =
            resolve_server_entries(proxy_server_nameserver, default_nameserver, protector).await;
    }
    if let Some(address) = selected {
        upstream = address;
    }
    let ips = crate::dns::resolve_host_protected(host, upstream, Some(protector)).await?;
    ensure!(!ips.is_empty(), "subscription host resolved to no address");
    if !allow_internal {
        ensure!(
            !ips.iter().any(|ip| is_internal_ip(*ip)),
            "subscription url host resolves to an internal address"
        );
    }
    Ok(ips
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect())
}

async fn resolve_server_entries(
    entries: &[String],
    default_nameserver: &[String],
    protector: &dyn SocketProtector,
) -> Option<SocketAddr> {
    for raw in entries {
        let Some(server) = crate::dns_plan::parse_server(raw) else {
            continue;
        };
        if let Ok(ip) = server.host.parse::<IpAddr>() {
            return Some(SocketAddr::new(ip, server.port));
        }
        for bootstrap in default_nameserver {
            let Ok(bootstrap) = bootstrap.trim().parse::<SocketAddr>() else {
                continue;
            };
            if let Ok(addresses) =
                crate::dns::resolve_host_protected(&server.host, bootstrap, Some(protector)).await
                && let Some(ip) = addresses.first()
            {
                return Some(SocketAddr::new(*ip, server.port));
            }
        }
    }
    None
}

async fn dial_protected(
    addresses: &[SocketAddr],
    protector: &dyn SocketProtector,
) -> Result<TcpStream> {
    let mut last = anyhow::anyhow!("no address to dial");
    for address in addresses {
        let socket = match socket2::Socket::new(
            socket2::Domain::for_address(*address),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        ) {
            Ok(socket) => socket,
            Err(error) => {
                last = error.into();
                continue;
            }
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            protector
                .protect_fd(socket.as_raw_fd(), address.is_ipv6())
                .context("protect fetch socket")?;
        }
        #[cfg(not(unix))]
        protector.protect_none().context("protect fetch socket")?;
        socket.set_nonblocking(true)?;
        match socket.connect(&(*address).into()) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => {}
            Err(error) => {
                last = error.into();
                continue;
            }
        }
        let stream = TcpStream::from_std(socket.into())?;
        if let Err(error) = stream.writable().await {
            last = error.into();
            continue;
        }
        if let Some(error) = stream.take_error()? {
            last = error.into();
            continue;
        }
        stream.set_nodelay(true)?;
        return Ok(stream);
    }
    Err(last)
}

pub(crate) fn tls_connector() -> Result<TlsConnector> {
    static CONNECTOR: OnceLock<Option<TlsConnector>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Some(TlsConnector::from(Arc::new(config)))
        })
        .clone()
        .context("build rustls client config")
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn send_http1<IO>(
    io: IO,
    request: http::Request<http_body_util::Empty<hyper::body::Bytes>>,
    max_bytes: usize,
) -> Result<(u16, Option<String>, Vec<u8>)>
where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut sender, connection) = http1::handshake(io).await.context("fetch http handshake")?;
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let mut response = sender
        .send_request(request)
        .await
        .context("fetch subscription")?;
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get(http::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if response.status().is_redirection() {
        return Ok((status, location, Vec::new()));
    }
    if !response.status().is_success() {
        bail!("subscription returned HTTP {status}");
    }
    if let Some(length) = response
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && length > max_bytes as u64
    {
        bail!("subscription declares {length} bytes, over the {max_bytes} byte cap");
    }
    let mut body = Vec::new();
    while let Some(frame) = response.body_mut().frame().await {
        let frame = frame.context("read subscription body")?;
        if let Ok(chunk) = frame.into_data() {
            if body.len() + chunk.len() > max_bytes {
                bail!("subscription is over the {max_bytes} byte cap");
            }
            body.extend_from_slice(&chunk);
        }
    }
    Ok((status, location, body))
}
