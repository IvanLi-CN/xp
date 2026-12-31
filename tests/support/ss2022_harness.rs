//! Shared harness for the SS2022 acceptance layers.
//!
//! Every helper here drives a **real** `xp-proxy` process over the packaged control
//! surface; nothing fakes the data plane. The reference client is the `shadowsocks`
//! crate (the same one Xray and Mihomo implement), so a passing roundtrip says the
//! wire format interoperates with a third-party implementation, not just with itself.

#![allow(dead_code)]

use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Child, ExitStatus, Stdio},
    task::{Context, Poll},
    time::Duration,
};

use base64::Engine as _;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream, UdpSocket},
    time::{Instant, sleep},
};
use xp_proxy_core::{
    CONTROL_PROTOCOL_VERSION, ListenerSnapshot, MembershipRef, MembershipTrafficStats,
    ProxySnapshot, UserSnapshot,
    control::{
        ControlOperation, ControlRequest, ControlResponse, GenerationState, decode_frame,
        encode_frame,
    },
    ss2022::{ClientConfig, METHOD_2022_BLAKE3_AES_128_GCM, SsAddress, decode_psk_b64},
};

/// Upper bound for every startup wait in this harness.
pub const STARTUP_WAIT: Duration = Duration::from_secs(10);
/// Upper bound for one protocol roundtrip or rejection probe.
pub const REPLY_WAIT: Duration = Duration::from_secs(5);
/// SS2022 listener endpoint used by the single-listener fixtures.
pub const ENDPOINT_ID: &str = "ss2022-e2e-endpoint";

/// Resolves the proxy binary without ever skipping the test.
///
/// `XP_E2E_PROXY_BIN` wins so the interop script can hand in one build. Otherwise the
/// binary next to `CARGO_BIN_EXE_xp` is used, falling back to the caller's
/// `target/debug/xp-proxy`.
pub fn proxy_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("XP_E2E_PROXY_BIN") {
        return PathBuf::from(path);
    }
    let beside_xp = PathBuf::from(env!("CARGO_BIN_EXE_xp")).with_file_name("xp-proxy");
    if beside_xp.is_file() {
        return beside_xp;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/xp-proxy")
}

fn checked_proxy_binary() -> PathBuf {
    let path = proxy_binary();
    assert!(
        path.is_file(),
        "missing xp-proxy binary at {}; build it with \
         `cargo build -p xp-proxy` or set XP_E2E_PROXY_BIN",
        path.display()
    );
    path
}

/// A fresh base64.StdEncoding 16-byte PSK.
pub fn psk_b64() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decodes a base64 PSK into the byte form the core client expects.
pub fn psk_bytes(value: &str) -> [u8; 16] {
    decode_psk_b64(value).expect("fixture PSK is valid base64")
}

/// The `<iPSK>:<uPSK>` password our subscriptions render for Mihomo and SS clients.
pub fn password(server_psk_b64: &str, user_psk_b64: &str) -> String {
    format!("{server_psk_b64}:{user_psk_b64}")
}

/// Builds a v3 snapshot with exactly one SS2022 listener.
///
/// `users` is `(user_id, Some(uPSK))` for published credentials; a `None` PSK is a
/// published identity with no SS2022 credential. `memberships` names the pairs the
/// listener authorizes.
pub fn snapshot_v3(
    port: u16,
    server_psk_b64: &str,
    users: &[(String, Option<String>)],
    memberships: &[(String, String)],
) -> ProxySnapshot {
    ProxySnapshot {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        generation: 1,
        listeners: vec![ListenerSnapshot::Ss2022 {
            bind: format!("127.0.0.1:{port}"),
            endpoint_id: ENDPOINT_ID.to_string(),
            method: METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
            server_psk_b64: server_psk_b64.to_string(),
        }],
        users: users
            .iter()
            .map(|(user_id, psk)| UserSnapshot {
                uuid: String::new(),
                user_id: user_id.clone(),
                ss2022_psk_b64: psk.clone(),
                hysteria2_password: None,
            })
            .collect(),
        memberships: memberships
            .iter()
            .map(|(user_id, endpoint_id)| MembershipRef {
                user_id: user_id.clone(),
                endpoint_id: endpoint_id.clone(),
            })
            .collect(),
        managed_tls_fallback_ready: Some(true),
        managed_tls_fallback_reason: None,
        cluster_id: xp_test_fixtures::primary_cluster_id().to_string(),
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        virtual_lans: Vec::new(),
    }
}

/// Picks a loopback port free for both the TCP and the UDP half of one listener.
pub async fn free_ss_port() -> u16 {
    for _ in 0..32 {
        let tcp = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind probe TCP port");
        let port = tcp.local_addr().expect("probe address").port();
        if UdpSocket::bind(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
    }
    panic!("no loopback port free for both TCP and UDP");
}

struct Guest {
    child: Child,
    stderr: PathBuf,
}

impl Guest {
    fn peek_exit(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn diagnostics(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One real `xp-proxy` child process plus its private directory.
pub struct ProxyFixture {
    dir: tempfile::TempDir,
    guest: Guest,
    socket: PathBuf,
    port: u16,
}

impl ProxyFixture {
    /// Starts a proxy with no active generation; the caller publishes one.
    pub fn spawn_bare() -> Self {
        let dir = tempfile::tempdir().expect("fixture tempdir");
        Self::spawn_in(dir, None, 0)
    }

    /// Starts a proxy and activates `snapshot` through `--snapshot`.
    pub async fn start(snapshot: ProxySnapshot) -> Self {
        let port = snapshot
            .listeners
            .iter()
            .find_map(|listener| match listener {
                ListenerSnapshot::Ss2022 { bind, .. } => bind
                    .parse::<SocketAddr>()
                    .ok()
                    .map(|address| address.port()),
                ListenerSnapshot::VlessXhttp { .. } | ListenerSnapshot::Hysteria2 { .. } => None,
            })
            .expect("fixture snapshot has an SS2022 listener");
        let dir = tempfile::tempdir().expect("fixture tempdir");
        let path = dir.path().join("snapshot.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&snapshot).expect("encode snapshot"),
        )
        .expect("write snapshot");
        let mut fixture = Self::spawn_in(dir, Some(path), port);
        fixture.wait_for_control_socket().await;
        fixture.wait_for_active().await;
        fixture
    }

    fn spawn_in(dir: tempfile::TempDir, snapshot: Option<PathBuf>, port: u16) -> Self {
        let socket = dir.path().join("xp-proxy.sock");
        let state_file = dir.path().join("last-successful-snapshot.json");
        let stderr = dir.path().join("xp-proxy.stderr.log");
        let stdout = std::fs::File::create(dir.path().join("xp-proxy.stdout.log"))
            .expect("create proxy stdout log");
        let stderr_file = std::fs::File::create(&stderr).expect("create proxy stderr log");
        let mut command = std::process::Command::new(checked_proxy_binary());
        command
            .arg("--control-socket")
            .arg(&socket)
            .arg("--state-file")
            .arg(&state_file)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr_file));
        if let Some(snapshot) = snapshot {
            command.arg("--snapshot").arg(snapshot);
        }
        let child = command.spawn().expect("spawn xp-proxy");
        Self {
            dir,
            guest: Guest { child, stderr },
            socket,
            port,
        }
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    /// Everything the proxy logged so far, for a failing assertion's message.
    pub fn diagnostics(&self) -> String {
        self.guest.diagnostics()
    }

    async fn wait_for_control_socket(&mut self) {
        let deadline = Instant::now() + STARTUP_WAIT;
        while Instant::now() < deadline {
            if tokio::net::UnixStream::connect(&self.socket).await.is_ok() {
                return;
            }
            if let Some(status) = self.guest.peek_exit() {
                panic!(
                    "xp-proxy exited with {status} before its control socket appeared: {}",
                    self.guest.diagnostics()
                );
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "xp-proxy control socket did not appear at {}: {}",
            self.socket.display(),
            self.guest.diagnostics()
        );
    }

    /// Waits until the control socket accepts requests.
    pub async fn wait_ready(&mut self) {
        self.wait_for_control_socket().await;
    }

    /// Waits for the startup snapshot to finish activating.
    ///
    /// Probing the TCP port with a bare connect would look like a probe to the
    /// listener and log a spurious protocol error, so readiness comes from the
    /// control socket's generation state instead.
    async fn wait_for_active(&mut self) {
        let deadline = Instant::now() + STARTUP_WAIT;
        let mut last = None;
        while Instant::now() < deadline {
            if let Some(status) = self.guest.peek_exit() {
                panic!(
                    "xp-proxy exited with {status} before activating: {}",
                    self.guest.diagnostics()
                );
            }
            if tokio::net::UnixStream::connect(&self.socket).await.is_ok() {
                match self.control(ControlOperation::Status).await {
                    Ok(response) => {
                        if response.error.is_none()
                            && matches!(response.state, GenerationState::Active)
                        {
                            return;
                        }
                        last = Some(response);
                    }
                    Err(error) => {
                        let exit = self
                            .guest
                            .peek_exit()
                            .map(|status| format!("exited with {status}"))
                            .unwrap_or_else(|| "is still running".to_string());
                        panic!(
                            "xp-proxy activation probe failed ({error}); the proxy {exit}: {}",
                            self.guest.diagnostics()
                        );
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "xp-proxy never activated {:#?}; stderr: {}",
            last,
            self.guest.diagnostics()
        );
    }

    /// Sends one control operation and returns the decoded response.
    ///
    /// A hung proxy or a half-written frame surfaces as an error instead of a
    /// panic, so [`Self::wait_for_active`] can report the child's own diagnostics.
    pub async fn control(&self, operation: ControlOperation) -> Result<ControlResponse, String> {
        let request = ControlRequest {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: "ss2022-e2e".to_string(),
            generation: 0,
            operation,
        };
        let exchange = async {
            let mut stream = tokio::net::UnixStream::connect(&self.socket)
                .await
                .map_err(|error| format!("connect control socket: {error}"))?;
            stream
                .write_all(&encode_frame(&request).expect("encode control request"))
                .await
                .map_err(|error| format!("write control request: {error}"))?;
            let mut header = [0u8; 4];
            stream
                .read_exact(&mut header)
                .await
                .map_err(|error| format!("read control response length: {error}"))?;
            let length = u32::from_be_bytes(header) as usize;
            let mut body = vec![0u8; length];
            stream
                .read_exact(&mut body)
                .await
                .map_err(|error| format!("read control response body: {error}"))?;
            let mut frame = header.to_vec();
            frame.extend_from_slice(&body);
            decode_frame(&frame).map_err(|error| format!("decode control response: {error}"))
        };
        tokio::time::timeout(STARTUP_WAIT, exchange)
            .await
            .map_err(|_| format!("control operation timed out after {STARTUP_WAIT:?}"))?
    }

    pub async fn status(&self) -> Result<ControlResponse, String> {
        self.control(ControlOperation::Status).await
    }

    /// Per-membership counters from the control socket's `TrafficStats` operation.
    pub async fn traffic_stats(&self) -> Vec<MembershipTrafficStats> {
        let response = match self.control(ControlOperation::TrafficStats).await {
            Ok(response) => response,
            Err(error) => panic!(
                "traffic stats request failed: {error}; stderr: {}",
                self.diagnostics()
            ),
        };
        assert!(
            response.error.is_none(),
            "traffic stats request failed: {:?}",
            response.error
        );
        response.membership_stats
    }
}

/// Loopback echo target for TCP payloads.
pub fn spawn_tcp_echo() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind echo listener");
    listener.set_nonblocking(true).expect("nonblocking echo");
    let address = listener.local_addr().expect("echo address");
    let listener = TcpListener::from_std(listener).expect("adopt echo listener");
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => {
                            if stream.write_all(&buffer[..read]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (address, task)
}

/// Loopback echo target for UDP payloads.
pub async fn spawn_udp_echo() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let socket = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .expect("bind UDP echo");
    let address = socket.local_addr().expect("UDP echo address");
    let task = tokio::spawn(async move {
        let mut buffer = vec![0u8; 65_535];
        loop {
            let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
                return;
            };
            if socket.send_to(&buffer[..length], peer).await.is_err() {
                return;
            }
        }
    });
    (address, task)
}

/// Target that greets every accepted TCP connection, so a caller holding only raw
/// handshake bytes can tell that the server authenticated and dialed it.
pub fn spawn_greeting_target() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind greeting target");
    listener.set_nonblocking(true).expect("nonblocking target");
    let address = listener.local_addr().expect("greeting address");
    let listener = TcpListener::from_std(listener).expect("adopt greeting listener");
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let _ = stream.write_all(b"ss2022-routing-ok").await;
                let mut sink = [0u8; 1024];
                while let Ok(read) = stream.read(&mut sink).await {
                    if read == 0 {
                        return;
                    }
                }
            });
        }
    });
    (address, task)
}

fn reference_server_config(proxy: SocketAddr, password: &str) -> shadowsocks::ServerConfig {
    shadowsocks::ServerConfig::new(
        proxy,
        password.to_string(),
        shadowsocks::crypto::CipherKind::AEAD2022_BLAKE3_AES_128_GCM,
    )
    .expect("reference client config")
}

/// TCP echo through the reference `shadowsocks` client with one MiB-style payload.
pub async fn reference_tcp_roundtrip(
    proxy: SocketAddr,
    password: &str,
    target: SocketAddr,
    payload: &[u8],
) -> io::Result<()> {
    use shadowsocks::{
        config::ServerType,
        context::Context,
        relay::{socks5::Address, tcprelay::proxy_stream::ProxyClientStream},
    };

    let context = Context::new_shared(ServerType::Local);
    let config = reference_server_config(proxy, password);
    let mut stream =
        ProxyClientStream::connect(context, &config, Address::SocketAddress(target)).await?;
    let first = payload.len().min(1024);
    stream
        .write_all(&payload[..first])
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("first write: {error}")))?;
    stream
        .write_all(&payload[first..])
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("second write: {error}")))?;
    stream
        .flush()
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("flush: {error}")))?;
    let mut echo = vec![0u8; payload.len()];
    stream
        .read_exact(&mut echo)
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("read echo: {error}")))?;
    assert_eq!(echo, payload, "reference client echo differs");
    stream.shutdown().await?;
    Ok(())
}

/// TCP echo through the reference client, writing `payload` in `chunk`-sized pieces.
///
/// Real clients hand the proxy whatever buffer their relay produced, so a bounded
/// write size is as legitimate as one large write.
pub async fn reference_tcp_roundtrip_in_chunks(
    proxy: SocketAddr,
    password: &str,
    target: SocketAddr,
    payload: &[u8],
    chunk: usize,
) -> io::Result<()> {
    use shadowsocks::{
        config::ServerType,
        context::Context,
        relay::{socks5::Address, tcprelay::proxy_stream::ProxyClientStream},
    };

    assert!(chunk > 0, "chunk size must be positive");
    let context = Context::new_shared(ServerType::Local);
    let config = reference_server_config(proxy, password);
    let mut stream =
        ProxyClientStream::connect(context, &config, Address::SocketAddress(target)).await?;
    for piece in payload.chunks(chunk) {
        stream.write_all(piece).await?;
    }
    stream.flush().await?;
    let mut echo = vec![0u8; payload.len()];
    stream.read_exact(&mut echo).await?;
    assert_eq!(echo, payload, "reference client echo differs");
    stream.shutdown().await?;
    Ok(())
}

/// UDP echo through the reference `shadowsocks` client's `ProxySocket`.
pub async fn reference_udp_roundtrip(
    proxy: SocketAddr,
    password: &str,
    target: SocketAddr,
    payload: &[u8],
) -> Result<(), String> {
    use shadowsocks::{ProxySocket, config::ServerType, context::Context, relay::socks5::Address};

    let context = Context::new_shared(ServerType::Local);
    let config = reference_server_config(proxy, password);
    let socket = ProxySocket::connect(context, &config)
        .await
        .map_err(|error| format!("reference UDP connect: {error}"))?;
    socket
        .send(&Address::SocketAddress(target), payload)
        .await
        .map_err(|error| format!("reference UDP send: {error}"))?;
    let mut buffer = vec![0u8; 2048];
    let (length, _address, _) = socket
        .recv(&mut buffer)
        .await
        .map_err(|error| format!("reference UDP receive: {error}"))?;
    if buffer[..length] != *payload {
        return Err("reference UDP echo differs".to_string());
    }
    Ok(())
}

/// Asserts the reference client gets no echo from `password` within [`REPLY_WAIT`].
pub async fn assert_reference_tcp_rejected(proxy: SocketAddr, password: &str, target: SocketAddr) {
    use shadowsocks::{
        config::ServerType,
        context::Context,
        relay::{socks5::Address, tcprelay::proxy_stream::ProxyClientStream},
    };

    let attempt = async {
        let context = Context::new_shared(ServerType::Local);
        let config = reference_server_config(proxy, password);
        let mut stream =
            ProxyClientStream::connect(context, &config, Address::SocketAddress(target)).await?;
        stream.write_all(b"rejected").await?;
        stream.flush().await?;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await?;
        Ok::<(), io::Error>(())
    };
    match tokio::time::timeout(REPLY_WAIT, attempt).await {
        Ok(Ok(())) => panic!("a rejected credential must not relay an echo"),
        Ok(Err(_)) => {}
        Err(_) => panic!(
            "the listener neither answered nor closed within {:?}",
            REPLY_WAIT
        ),
    }
}

/// Captures one real client handshake without a server, so the exact bytes can be
/// replayed against the live listener.
pub async fn captured_handshake(client: &ClientConfig, target: SocketAddr) -> Vec<u8> {
    let capture = Capture::default();
    let session = xp_proxy_core::ss2022::connect_tcp(capture, client, &SsAddress::Ip(target))
        .await
        .expect("capture client handshake");
    session.into_inner().bytes
}

/// Captures fresh handshakes until one starts with `first_byte`.
///
/// The salt is random and its first byte is not addressable through a public client
/// API, so the acceptance property ("a salt may start with 0x16, 'P' or 'G' and is
/// still served") is exercised by sampling real handshakes.
pub async fn handshake_with_first_byte(
    client: &ClientConfig,
    target: SocketAddr,
    first_byte: u8,
) -> Vec<u8> {
    for _ in 0..4096 {
        let bytes = captured_handshake(client, target).await;
        if bytes.first() == Some(&first_byte) {
            return bytes;
        }
    }
    panic!("no captured salt began with {first_byte:#04x} in 4096 samples");
}

/// Sends raw bytes to `address` and returns the first response chunk (empty on EOF).
pub async fn read_after_sending(address: SocketAddr, bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(bytes).await?;
    stream.flush().await?;
    let mut buffer = [0u8; 4096];
    let read = stream.read(&mut buffer).await?;
    Ok(buffer[..read].to_vec())
}

/// Asserts that `address` answers `bytes` with zero response bytes and closes.
pub async fn assert_no_response(address: SocketAddr, bytes: &[u8]) {
    let probe = async {
        let mut stream = TcpStream::connect(address).await?;
        let _ = stream.write_all(bytes).await;
        let _ = stream.flush().await;
        let mut buffer = [0u8; 64];
        let read = stream.read(&mut buffer).await;
        Ok::<_, io::Error>(match read {
            Ok(0) => None,
            Ok(read) => Some((read, buffer[..read].to_vec())),
            Err(_) => None,
        })
    };
    match tokio::time::timeout(REPLY_WAIT, probe).await {
        Ok(Ok(None)) => {}
        Ok(Ok(Some((read, bytes)))) => {
            panic!("probe received {read} bytes instead of a silent close: {bytes:02x?}")
        }
        Ok(Err(error)) => panic!("probe connection failed before closing: {error}"),
        Err(_) => panic!("probe neither answered nor closed within {REPLY_WAIT:?}"),
    }
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
}

impl AsyncRead for Capture {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncWrite for Capture {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.bytes.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
