//! Hysteria2 QUIC listener: TLS/QUIC endpoint, `userpass` auth, HTTP/3
//! masquerade and the TCP/UDP relay data paths.
//!
//! One [`Hysteria2Server`] belongs to exactly one generation and owns the QUIC
//! endpoint for one `bind`. The H3 driver and the `0x401` hijack share the same
//! QUIC connection through [`H3DispatchConnection`].

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use h3::server::RequestStream;
use http::{Request, Response, StatusCode};
use quinn::{Runtime, VarInt};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{UdpSocket, lookup_host},
    sync::{Notify, mpsc, watch},
};
use xp_proxy_core::{
    GenerationManager, MembershipRef, UserSnapshot,
    control::{GenerationState, Hysteria2MasqueradeSnapshot, ListenerSnapshot},
    hysteria2::{
        Client, ClientConfig, ObfsUdpSocket, Reassembler, TcpResponse, TcpStatus, UdpPacket,
        parse_userpass, read_tcp_request, write_tcp_response,
    },
};

use crate::{
    dial,
    hysteria2_h3::{H3DispatchConnection, HijackedStream, PrefixedStream},
    listen,
    traffic::{TrafficContext, TrafficScope},
};

/// A complete QUIC handshake and auth exchange must finish inside this window.
const CONNECTION_IDLE_GRACE: Duration = Duration::from_secs(2);
const UDP_REASSEMBLY_CAPACITY: usize = 1024;
const UDP_REASSEMBLY_TTL: Duration = Duration::from_secs(10);
const UDP_SESSION_LIMIT: usize = 1024;
const UDP_SESSION_QUEUE: usize = 64;
const UDP_MAX_DATAGRAM: usize = 65_535;
const DEFAULT_MAX_DATAGRAM_SIZE: usize = 1200;
const MAX_HOP_PORTS: u16 = 128;

/// The authenticated identity of one QUIC connection.
#[derive(Clone)]
struct AuthState {
    scope: TrafficScope,
}

/// One generation's Hysteria2 listener.
pub(crate) struct Hysteria2Server {
    endpoint_id: String,
    users: HashMap<String, String>,
    traffic: Arc<TrafficContext>,
    obfs_password: Option<String>,
    cert_pin_sha256: Option<String>,
    masquerade: Hysteria2MasqueradeSnapshot,
    proxy_client: Option<reqwest::Client>,
    udp_enabled: bool,
    endpoints: Vec<quinn::Endpoint>,
    primary: usize,
}

impl Hysteria2Server {
    /// Builds the QUIC endpoint from a bound UDP socket. Every bind and TLS load
    /// happens before the generation is exposed.
    pub(crate) fn build(
        listener: &ListenerSnapshot,
        users: &[UserSnapshot],
        memberships: &[MembershipRef],
        traffic: Arc<TrafficContext>,
        udp: UdpSocket,
    ) -> Result<Self, String> {
        let ListenerSnapshot::Hysteria2 {
            bind: _,
            endpoint_id,
            cert_path,
            key_path,
            cert_pin_sha256,
            obfs_password,
            bandwidth,
            congestion,
            masquerade,
            hop_range,
            udp_enabled,
            quic,
            ..
        } = listener
        else {
            return Err("not a Hysteria2 listener".to_string());
        };
        if let Some(password) = obfs_password.as_deref()
            && password.len() < 4
        {
            return Err("Hysteria2 Salamander password must be at least 4 bytes".to_string());
        }
        let mut user_passwords = HashMap::new();
        for membership in memberships {
            if membership.endpoint_id != *endpoint_id {
                continue;
            }
            let Some(user) = users.iter().find(|user| user.user_id == membership.user_id) else {
                continue;
            };
            if let Some(password) = &user.hysteria2_password {
                user_passwords.insert(membership.user_id.to_ascii_lowercase(), password.clone());
            }
        }
        load_certificate(cert_path, key_path)?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let resolver = Arc::new(FileCertResolver {
            cert_path: PathBuf::from(cert_path),
            key_path: PathBuf::from(key_path),
        });
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
            .map_err(|error| format!("Hysteria2 QUIC TLS configuration failed: {error}"))?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(
            Duration::from_secs(quic.max_idle_timeout_secs.max(1))
                .try_into()
                .map_err(|error| format!("invalid Hysteria2 idle timeout: {error}"))?,
        ));
        transport.max_concurrent_bidi_streams(VarInt::from_u32(quic.max_incoming_streams));
        transport.stream_receive_window(VarInt::from_u32(quic.stream_receive_window));
        transport.receive_window(VarInt::from_u32(quic.connection_receive_window));
        transport.datagram_receive_buffer_size(Some(4 << 20));
        transport.datagram_send_buffer_size(4 << 20);
        if *congestion == xp_proxy_core::control::Hysteria2CongestionSnapshot::Brutal {
            let bandwidth = bandwidth.as_ref().ok_or_else(|| {
                "Hysteria2 Brutal congestion requires configured bandwidth".to_string()
            })?;
            transport.congestion_controller_factory(Arc::new(crate::brutal::BrutalConfig::new(
                u64::from(bandwidth.down_mbps) * 1_000_000,
            )));
        } else {
            transport
                .congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
        }
        server.transport_config(Arc::new(transport));

        let runtime = quinn::default_runtime()
            .ok_or_else(|| "no async runtime available for Hysteria2".to_string())?;
        let primary_address = udp
            .local_addr()
            .map_err(|error| format!("Hysteria2 UDP address failed: {error}"))?;
        let mut endpoints = vec![build_endpoint(
            udp,
            server.clone(),
            obfs_password.as_deref(),
            runtime.clone(),
        )?];
        if let Some(range) = hop_range {
            if range.start > range.end {
                return Err("Hysteria2 port range start is after its end".to_string());
            }
            let count = u32::from(range.end - range.start) + 1;
            if count > u32::from(MAX_HOP_PORTS) {
                return Err(format!(
                    "Hysteria2 port range exceeds {MAX_HOP_PORTS} ports"
                ));
            }
            for port in range.start..=range.end {
                if port == primary_address.port() {
                    continue;
                }
                let socket = listen::bind_udp(SocketAddr::new(primary_address.ip(), port))
                    .map_err(|error| format!("Hysteria2 hop UDP bind failed: {port}: {error}"))?;
                endpoints.push(build_endpoint(
                    socket,
                    server.clone(),
                    obfs_password.as_deref(),
                    runtime.clone(),
                )?);
            }
        }

        let proxy_client = match masquerade {
            Hysteria2MasqueradeSnapshot::Proxy { .. } => Some(
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .map_err(|error| format!("Hysteria2 masquerade client failed: {error}"))?,
            ),
            _ => None,
        };
        Ok(Self {
            endpoint_id: endpoint_id.clone(),
            users: user_passwords,
            traffic,
            obfs_password: obfs_password.clone(),
            cert_pin_sha256: cert_pin_sha256.clone(),
            masquerade: masquerade.clone(),
            proxy_client,
            udp_enabled: *udp_enabled,
            endpoints,
            primary: 0,
        })
    }

    /// Accepts QUIC connections until the generation stops. The QUIC endpoint is
    /// closed before the bind is released so a same-bind generation can rebind.
    pub(crate) async fn serve(
        self: Arc<Self>,
        stop: Arc<Notify>,
        runtime: Arc<crate::ListenerRuntime>,
        bind: SocketAddr,
        manager: GenerationManager,
    ) {
        let mut tasks = Vec::with_capacity(self.endpoints.len());
        for endpoint in self.endpoints.clone() {
            let server = self.clone();
            let manager = manager.clone();
            tasks.push(tokio::spawn(async move {
                accept_loop(endpoint, server, manager).await;
            }));
        }
        let _ = stop.notified().await;
        for endpoint in &self.endpoints {
            endpoint.close(0u32.into(), b"shutdown");
        }
        for task in tasks {
            let _ = task.await;
        }
        for endpoint in &self.endpoints {
            let _ = tokio::time::timeout(CONNECTION_IDLE_GRACE, endpoint.wait_idle()).await;
        }
        let _ = runtime.stop_token(bind);
    }

    pub(crate) fn has_members(&self) -> bool {
        !self.users.is_empty()
    }

    pub(crate) fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    /// Loopback authenticated round-trip through the real QUIC/H3 listener.
    ///
    /// A zero-member listener is bind-only, matching the SS2022 activation rule.
    pub(crate) async fn self_test(&self) -> Result<(), String> {
        if !self.has_members() {
            return Ok(());
        }
        let (user, password) = self
            .users
            .iter()
            .next()
            .ok_or_else(|| "Hysteria2 listener has no authorized membership".to_string())?;
        let local = self.endpoints[self.primary]
            .local_addr()
            .map_err(|error| format!("Hysteria2 local address failed: {error}"))?;
        let config = ClientConfig {
            server: crate::ss2022_listener::loopback_address(local),
            server_name: "localhost".to_string(),
            cert_pin_sha256: self.cert_pin_sha256.clone(),
            allow_insecure: self.cert_pin_sha256.is_none(),
            self_test: true,
            obfs_password: self.obfs_password.clone(),
        };
        let client = Client::connect(config, &format!("{user}:{password}"))
            .await
            .map_err(|error| format!("Hysteria2 client connect failed: {error}"))?;
        let (sink, sink_task) = crate::ss2022_listener::start_self_test_sink().await?;
        let payload = b"xp-proxy hysteria2 self-test";
        let result = async {
            let mut stream = client
                .open_tcp(&sink.to_string())
                .await
                .map_err(|error| format!("Hysteria2 TCP self-test open failed: {error}"))?;
            stream
                .write_all(payload)
                .await
                .map_err(|error| format!("Hysteria2 TCP self-test write failed: {error}"))?;
            let mut echoed = vec![0u8; payload.len()];
            stream
                .read_exact(&mut echoed)
                .await
                .map_err(|error| format!("Hysteria2 TCP self-test read failed: {error}"))?;
            if echoed != payload {
                return Err("Hysteria2 TCP self-test echo mismatch".to_string());
            }
            if self.udp_enabled {
                let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .map_err(|error| format!("Hysteria2 UDP self-test sink failed: {error}"))?;
                let echo_addr = echo
                    .local_addr()
                    .map_err(|error| format!("Hysteria2 UDP self-test address failed: {error}"))?;
                let echo_task = tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    loop {
                        let Ok((read, peer)) = echo.recv_from(&mut buffer).await else {
                            break;
                        };
                        let _ = echo.send_to(&buffer[..read], peer).await;
                    }
                });
                let packet = UdpPacket {
                    session_id: 7,
                    packet_id: 0,
                    fragment_id: 0,
                    fragment_count: 1,
                    address: echo_addr.to_string(),
                    payload: b"xp-proxy hysteria2 udp self-test".to_vec(),
                };
                let udp_result = async {
                    client
                        .send_udp(&packet)
                        .map_err(|error| format!("Hysteria2 UDP self-test send failed: {error}"))?;
                    let response = tokio::time::timeout(Duration::from_secs(2), client.recv_udp())
                        .await
                        .map_err(|_| "Hysteria2 UDP self-test timed out".to_string())?
                        .map_err(|error| {
                            format!("Hysteria2 UDP self-test receive failed: {error}")
                        })?;
                    if response.payload != packet.payload {
                        return Err("Hysteria2 UDP self-test echo mismatch".to_string());
                    }
                    Ok(())
                }
                .await;
                echo_task.abort();
                udp_result?;
            }
            Ok(())
        }
        .await;
        sink_task.abort();
        client.close().await;
        result
    }

    fn authenticate(&self, value: &str, peer: SocketAddr, self_test: bool) -> Option<AuthState> {
        let parsed = parse_userpass(value).ok()?;
        let password = self.users.get(&parsed.username)?;
        if password != &parsed.password {
            return None;
        }
        if self_test && peer.ip().is_loopback() {
            return Some(AuthState {
                scope: self.traffic.unattributed(),
            });
        }
        let scope = self
            .traffic
            .for_ss2022(&parsed.username, &self.endpoint_id, Some(peer))?;
        Some(AuthState { scope })
    }

    async fn handle_request(
        &self,
        request: Request<()>,
        stream: &mut RequestStream<PrefixedStream, Bytes>,
        auth: &watch::Sender<Option<AuthState>>,
        peer: SocketAddr,
    ) -> anyhow::Result<()> {
        if request.method() == http::Method::POST && request.uri().path() == "/auth" {
            let value = request
                .headers()
                .get("hysteria-auth")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let self_test = request
                .headers()
                .get("x-xp-self-test")
                .is_some_and(|value| value == "1");
            if let Some(state) = self.authenticate(value, peer, self_test) {
                auth.send_replace(Some(state));
                let response = Response::builder()
                    .status(StatusCode::from_u16(233)?)
                    .header(
                        "hysteria-udp",
                        if self.udp_enabled { "true" } else { "false" },
                    )
                    .header("hysteria-cc-rx", "auto")
                    .body(())?;
                stream.send_response(response).await?;
                stream.finish().await?;
                return Ok(());
            }
        }
        self.masquerade(request, stream).await
    }

    async fn masquerade(
        &self,
        request: Request<()>,
        stream: &mut RequestStream<PrefixedStream, Bytes>,
    ) -> anyhow::Result<()> {
        use xp_proxy_core::control::Hysteria2MasqueradeSnapshot as Masquerade;
        match &self.masquerade {
            Masquerade::String { content, status } => {
                let status = StatusCode::from_u16(*status).unwrap_or(StatusCode::OK);
                send_body(
                    stream,
                    status,
                    "text/plain; charset=utf-8",
                    content.as_bytes(),
                )
                .await
            }
            Masquerade::File { dir } => {
                let Some(path) = safe_file_path(dir, request.uri().path()) else {
                    return send_body(stream, StatusCode::NOT_FOUND, "text/plain", b"not found")
                        .await;
                };
                match tokio::fs::read(&path).await {
                    Ok(body) => send_body(stream, StatusCode::OK, "text/plain", &body).await,
                    Err(_) => {
                        send_body(stream, StatusCode::NOT_FOUND, "text/plain", b"not found").await
                    }
                }
            }
            Masquerade::Proxy { url } => {
                let Some(client) = &self.proxy_client else {
                    return send_body(
                        stream,
                        StatusCode::BAD_GATEWAY,
                        "text/plain",
                        b"bad gateway",
                    )
                    .await;
                };
                let path = request
                    .uri()
                    .path_and_query()
                    .map(|path| path.as_str())
                    .unwrap_or("/");
                let target = format!("{}{}", url.trim_end_matches('/'), path);
                match client.get(&target).send().await {
                    Ok(response) => {
                        let status = StatusCode::from_u16(response.status().as_u16())
                            .unwrap_or(StatusCode::BAD_GATEWAY);
                        let content_type = response
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        match response.bytes().await {
                            Ok(body) if body.len() <= 2 * 1024 * 1024 => {
                                send_body(stream, status, &content_type, &body).await
                            }
                            Ok(_) => {
                                send_body(
                                    stream,
                                    StatusCode::BAD_GATEWAY,
                                    "text/plain",
                                    b"masquerade response too large",
                                )
                                .await
                            }
                            Err(_) => {
                                send_body(
                                    stream,
                                    StatusCode::BAD_GATEWAY,
                                    "text/plain",
                                    b"bad gateway",
                                )
                                .await
                            }
                        }
                    }
                    Err(_) => {
                        send_body(
                            stream,
                            StatusCode::BAD_GATEWAY,
                            "text/plain",
                            b"bad gateway",
                        )
                        .await
                    }
                }
            }
            Masquerade::NotFound => {
                send_body(stream, StatusCode::NOT_FOUND, "text/plain", b"not found").await
            }
        }
    }
}

async fn send_body(
    stream: &mut RequestStream<PrefixedStream, Bytes>,
    status: StatusCode,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let response = Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("content-length", body.len())
        .body(())?;
    stream.send_response(response).await?;
    if !body.is_empty() {
        stream.send_data(Bytes::copy_from_slice(body)).await?;
    }
    stream.finish().await?;
    Ok(())
}

fn safe_file_path(dir: &str, uri_path: &str) -> Option<std::path::PathBuf> {
    let relative = uri_path.trim_start_matches('/');
    if relative.is_empty() {
        return None;
    }
    let path = Path::new(relative);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    Some(Path::new(dir).join(path))
}

/// Reads the certificate pair for every handshake so a managed renewal does not
/// need a new generation.
#[derive(Debug)]
struct FileCertResolver {
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl rustls::server::ResolvesServerCert for FileCertResolver {
    fn resolve(
        &self,
        _client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let (certs, key) =
            load_certificate(self.cert_path.to_str()?, self.key_path.to_str()?).ok()?;
        let signing_key = rustls::crypto::ring::sign::any_supported_type(&key).ok()?;
        Some(Arc::new(rustls::sign::CertifiedKey::new(
            certs,
            signing_key,
        )))
    }
}

fn load_certificate(
    cert_path: &str,
    key_path: &str,
) -> Result<
    (
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ),
    String,
> {
    let mut cert_reader = std::io::BufReader::new(
        std::fs::File::open(cert_path)
            .map_err(|error| format!("Hysteria2 certificate open failed: {error}"))?,
    );
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Hysteria2 certificate parse failed: {error}"))?;
    if certs.is_empty() {
        return Err("Hysteria2 certificate file is empty".to_string());
    }
    let mut key_reader = std::io::BufReader::new(
        std::fs::File::open(key_path)
            .map_err(|error| format!("Hysteria2 key open failed: {error}"))?,
    );
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|error| format!("Hysteria2 key parse failed: {error}"))?
        .ok_or_else(|| "Hysteria2 key file is empty".to_string())?;
    Ok((certs, key))
}

fn build_endpoint(
    udp: UdpSocket,
    server: quinn::ServerConfig,
    obfs_password: Option<&str>,
    runtime: Arc<dyn Runtime>,
) -> Result<quinn::Endpoint, String> {
    let endpoint = if let Some(password) = obfs_password {
        let socket = Arc::new(ObfsUdpSocket::new(udp, password));
        quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(server),
            socket,
            runtime,
        )
    } else {
        let socket = udp
            .into_std()
            .map_err(|error| format!("Hysteria2 UDP socket conversion failed: {error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("Hysteria2 UDP socket setup failed: {error}"))?;
        quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server),
            socket,
            runtime,
        )
    };
    endpoint.map_err(|error| format!("Hysteria2 QUIC endpoint failed: {error}"))
}

async fn accept_loop(
    endpoint: quinn::Endpoint,
    server: Arc<Hysteria2Server>,
    manager: GenerationManager,
) {
    while let Some(incoming) = endpoint.accept().await {
        if matches!(
            manager.state().0,
            GenerationState::Draining | GenerationState::Stopped
        ) {
            incoming.refuse();
            continue;
        }
        let connecting = match incoming.accept() {
            Ok(connecting) => connecting,
            Err(error) => {
                eprintln!("hysteria2 accept failed: {error}");
                continue;
            }
        };
        let server = server.clone();
        tokio::spawn(async move {
            match connecting.await {
                Ok(connection) => handle_connection(connection, server).await,
                Err(error) => eprintln!("hysteria2 connection failed: {error}"),
            }
        });
    }
}

async fn handle_connection(connection: quinn::Connection, server: Arc<Hysteria2Server>) {
    let (hijacked_tx, hijacked_rx) = mpsc::unbounded_channel();
    let (auth_tx, auth_rx) = watch::channel(None);
    tokio::spawn(relay_hijacked(hijacked_rx, auth_rx.clone()));
    if server.udp_enabled {
        tokio::spawn(handle_udp(connection.clone(), auth_rx.clone()));
    }
    let dispatch = H3DispatchConnection::new(h3_quinn::Connection::new(connection.clone()));
    let mut h3 = match h3::server::Connection::new(dispatch).await {
        Ok(h3) => h3,
        Err(error) => {
            eprintln!("hysteria2 h3 setup failed: {error}");
            return;
        }
    };
    loop {
        match h3.accept().await {
            Ok(Some(resolver)) => {
                let (request, mut stream) = match resolver.resolve_request().await {
                    Ok(pair) => pair,
                    Err(error) => {
                        eprintln!("hysteria2 h3 request failed: {error}");
                        break;
                    }
                };
                if let Err(error) = server
                    .handle_request(request, &mut stream, &auth_tx, connection.remote_address())
                    .await
                {
                    eprintln!("hysteria2 h3 response failed: {error:#}");
                }
                if auth_rx.borrow().is_some() {
                    // Let the H3 driver flush the auth response before the
                    // raw dispatcher takes over the connection.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                eprintln!("hysteria2 h3 connection failed: {error}");
                break;
            }
        }
    }
    // Clients may drop their H3 driver right after auth. From here the raw
    // dispatcher owns `0x401` streams so those relays outlive HTTP/3. Keep the
    // H3 driver alive without polling it: dropping it would close QUIC.
    let hold = connection.clone();
    tokio::spawn(async move {
        hold.closed().await;
        drop(h3);
    });
    crate::hysteria2_h3::raw_accept_loop(connection, hijacked_tx).await;
}

async fn relay_hijacked(
    mut rx: mpsc::UnboundedReceiver<HijackedStream>,
    auth: watch::Receiver<Option<AuthState>>,
) {
    while let Some(stream) = rx.recv().await {
        let Some(auth) = auth.borrow().clone() else {
            continue;
        };
        tokio::spawn(async move {
            if let Err(error) = relay_tcp(stream, auth).await {
                eprintln!("hysteria2 tcp relay failed: {error:#}");
            }
        });
    }
}

async fn relay_tcp(mut stream: HijackedStream, auth: AuthState) -> anyhow::Result<()> {
    let request = read_tcp_request(&mut stream).await?;
    let target = match dial::connect_authority(&request.address).await {
        Ok(target) => target,
        Err(error) => {
            let _ = write_tcp_response(
                &mut stream,
                &TcpResponse {
                    status: TcpStatus::Error,
                    message: error.to_string(),
                    padding: Vec::new(),
                },
            )
            .await;
            return Ok(());
        }
    };
    write_tcp_response(
        &mut stream,
        &TcpResponse {
            status: TcpStatus::Ok,
            message: String::new(),
            padding: Vec::new(),
        },
    )
    .await?;
    let mut client = CountedDuplex::new(stream, auth.scope.clone(), Direction::Uplink);
    let mut target = CountedDuplex::new(target, auth.scope, Direction::Downlink);
    tokio::io::copy_bidirectional(&mut client, &mut target).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Direction {
    Uplink,
    Downlink,
}

struct CountedDuplex<T> {
    inner: T,
    scope: TrafficScope,
    read_direction: Direction,
}

impl<T> CountedDuplex<T> {
    fn new(inner: T, scope: TrafficScope, read_direction: Direction) -> Self {
        Self {
            inner,
            scope,
            read_direction,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CountedDuplex<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &result {
            let read = buf.filled().len().saturating_sub(before) as u64;
            match self.read_direction {
                Direction::Uplink => self.scope.add_uplink(read),
                Direction::Downlink => self.scope.add_downlink(read),
            }
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CountedDuplex<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct UdpSession {
    tx: mpsc::Sender<Vec<u8>>,
}

async fn handle_udp(connection: quinn::Connection, auth: watch::Receiver<Option<AuthState>>) {
    let mut reassembler = Reassembler::new(UDP_REASSEMBLY_CAPACITY, UDP_REASSEMBLY_TTL);
    let mut sessions: HashMap<u32, UdpSession> = HashMap::new();
    loop {
        let datagram = match connection.read_datagram().await {
            Ok(datagram) => datagram,
            Err(_) => break,
        };
        let Some(auth) = auth.borrow().clone() else {
            continue;
        };
        let packet = match UdpPacket::decode(&datagram) {
            Ok(packet) => packet,
            Err(_) => continue,
        };
        let Some(reassembled) = reassembler.insert(packet).ok().flatten() else {
            continue;
        };
        auth.scope.add_uplink(reassembled.payload.len() as u64);
        if !sessions.contains_key(&reassembled.session_id) {
            if sessions.len() >= UDP_SESSION_LIMIT {
                sessions.clear();
            }
            let target = match lookup_host(&reassembled.address).await {
                Ok(mut addrs) => match addrs.next() {
                    Some(target) => target,
                    None => continue,
                },
                Err(_) => continue,
            };
            let bind = if target.is_ipv4() {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            } else {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            };
            let socket = match UdpSocket::bind(bind).await {
                Ok(socket) => socket,
                Err(_) => continue,
            };
            if socket.connect(target).await.is_err() {
                continue;
            }
            let (tx, rx) = mpsc::channel(UDP_SESSION_QUEUE);
            let connection = connection.clone();
            let scope = auth.scope.clone();
            let address = reassembled.address.clone();
            let session_id = reassembled.session_id;
            tokio::spawn(udp_session(
                rx, socket, connection, session_id, address, scope,
            ));
            sessions.insert(session_id, UdpSession { tx });
        }
        if let Some(session) = sessions.get(&reassembled.session_id)
            && session.tx.send(reassembled.payload).await.is_err()
        {
            sessions.remove(&reassembled.session_id);
        }
    }
}

async fn udp_session(
    mut rx: mpsc::Receiver<Vec<u8>>,
    socket: UdpSocket,
    connection: quinn::Connection,
    session_id: u32,
    address: String,
    scope: TrafficScope,
) {
    let mut buffer = vec![0u8; UDP_MAX_DATAGRAM];
    let mut packet_id = 0u16;
    loop {
        tokio::select! {
            _ = connection.closed() => break,
            outgoing = rx.recv() => {
                let Some(payload) = outgoing else { break; };
                if socket.send(&payload).await.is_err() {
                    break;
                }
            }
            received = socket.recv(&mut buffer) => {
                let Ok(read) = received else { break; };
                scope.add_downlink(read as u64);
                let packet = UdpPacket {
                    session_id,
                    packet_id,
                    fragment_id: 0,
                    fragment_count: 1,
                    address: address.clone(),
                    payload: buffer[..read].to_vec(),
                };
                let max_datagram = connection
                    .max_datagram_size()
                    .unwrap_or(DEFAULT_MAX_DATAGRAM_SIZE)
                    .min(xp_proxy_core::hysteria2::MAX_DATAGRAM_FRAME_SIZE);
                let frames = match packet.encode_fragments(max_datagram) {
                    Ok(frames) => frames,
                    Err(_) => continue,
                };
                for frame in frames {
                    if connection.send_datagram(Bytes::from(frame)).is_err() {
                        return;
                    }
                }
                packet_id = packet_id.wrapping_add(1);
            }
        }
    }
}
