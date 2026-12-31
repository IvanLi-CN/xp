//! Standalone outbound dialers for Virtual LAN Hub streams.
//!
//! Unlike [`crate::Pool`], REALITY `0x04` streams never enter the XMUX pool so long-lived
//! overlay tunnels cannot exhaust ordinary proxy concurrency or reuse limits.

use crate::keys::reality_material;
use crate::outbound::{Flow, Hysteria2Spec, RealitySpec};
use crate::reality_tls;
use bytes::{Buf, Bytes};
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::AbortHandle;
use xp_proxy_core::hysteria2::{
    Client as Hysteria2Client, ClientConfig as Hysteria2ClientConfig,
    ClientError as Hysteria2ClientError, Hysteria2TcpStream,
};
use xp_proxy_core::reality::RealityClientHelloConfig;
use xp_proxy_core::socket_protect::SocketProtector;
use xp_proxy_core::vless::encode_vlan_request;

const VLAN_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Classified failure from opening a standalone Virtual LAN Hub stream.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VlanDialError {
    #[error("socket protection failed: {0}")]
    Protect(String),
    #[error("outer hub authentication rejected: {0}")]
    OuterAuthRejected(String),
    #[error("hub connect failed: {0}")]
    Connect(String),
    #[error("hub protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug)]
struct RecordingProtector<'a> {
    inner: &'a dyn SocketProtector,
    failed: AtomicBool,
}

impl SocketProtector for RecordingProtector<'_> {
    #[cfg(unix)]
    fn protect_fd(&self, fd: std::os::fd::RawFd, is_ipv6: bool) -> io::Result<()> {
        let res = self.inner.protect_fd(fd, is_ipv6);
        if res.is_err() {
            self.failed.store(true, Ordering::SeqCst);
        }
        res
    }

    #[cfg(not(unix))]
    fn protect_none(&self) -> io::Result<()> {
        let res = self.inner.protect_none();
        if res.is_err() {
            self.failed.store(true, Ordering::SeqCst);
        }
        res
    }
}

/// Dials a standalone TCP + REALITY + H2 connection and opens a `0x04` Virtual LAN stream.
///
/// `pipelined_hello` is appended directly behind the VLESS request header. Any trailing
/// bytes delivered in the same H2 DATA chunk as the `[0x00, 0x00]` VLESS response prefix
/// remain buffered in the returned stream so pipelined `SERVER_CHALLENGE` frames are intact.
pub async fn open_reality_vlan_stream(
    spec: &RealitySpec,
    vlan_id: &str,
    pipelined_hello: &[u8],
    protector: Option<&dyn SocketProtector>,
) -> Result<Flow, VlanDialError> {
    xp_proxy_core::XhttpConfig {
        path: spec.path.clone(),
        mode: "stream-one".into(),
        xmux: spec.xmux.clone(),
    }
    .validate()
    .map_err(|err| VlanDialError::Protocol(err.to_string()))?;
    let material = reality_material(&spec.server_public_key, &spec.private_key, &spec.short_id)
        .map_err(|err| VlanDialError::Protocol(err.to_string()))?;
    let mut header = encode_vlan_request(spec.uuid, vlan_id, &[])
        .map_err(|err| VlanDialError::Protocol(err.to_string()))?;
    header.extend_from_slice(pipelined_hello);

    let tcp = tokio::time::timeout(VLAN_DIAL_TIMEOUT, dial_tcp_vlan(spec.remote, protector))
        .await
        .map_err(|_| VlanDialError::Connect("reality TCP dial timed out".into()))??;

    let unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| VlanDialError::Connect(err.to_string()))?
        .as_secs() as u32;
    let tls = tokio::time::timeout(
        VLAN_DIAL_TIMEOUT,
        reality_tls::connect(
            tcp,
            RealityClientHelloConfig {
                server_name: spec.server_name.clone(),
                server_public_key: material.public_key,
                short_id: material.short_id,
                unix_seconds,
                version: [1, 8, 0, 0],
                alpn: vec!["h2".into()],
            },
            material.private_key,
        ),
    )
    .await
    .map_err(|_| VlanDialError::Connect("reality TLS handshake timed out".into()))?
    .map_err(|err| VlanDialError::Connect(err.to_string()))?;

    let (sender, connection) = tokio::time::timeout(
        VLAN_DIAL_TIMEOUT,
        h2::client::Builder::new()
            .initial_window_size(256 * 1024)
            .initial_connection_window_size(1024 * 1024)
            .handshake(tls),
    )
    .await
    .map_err(|_| VlanDialError::Connect("h2 handshake timed out".into()))?
    .map_err(|err| VlanDialError::Connect(err.to_string()))?;

    let driver = tokio::spawn(async move {
        let _ = connection.await;
    })
    .abort_handle();
    let driver_guard = DriverGuard(driver);

    let uri = format!(
        "https://{}{}/?x_padding={}",
        spec.server_name,
        spec.path.trim_end_matches('/'),
        "x".repeat(100)
    );
    let request = http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/octet-stream")
        .body(())
        .map_err(|err| VlanDialError::Protocol(err.to_string()))?;

    let (response_fut, mut send) = tokio::time::timeout(VLAN_DIAL_TIMEOUT, sender.ready())
        .await
        .map_err(|_| VlanDialError::Connect("h2 sender ready timed out".into()))?
        .map_err(|err| VlanDialError::Connect(err.to_string()))?
        .send_request(request, false)
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;

    tokio::time::timeout(
        VLAN_DIAL_TIMEOUT,
        send_h2_bytes(&mut send, Bytes::from(header)),
    )
    .await
    .map_err(|_| VlanDialError::Connect("h2 vlan header upload timed out".into()))??;

    let response = tokio::time::timeout(VLAN_DIAL_TIMEOUT, response_fut)
        .await
        .map_err(|_| VlanDialError::Connect("h2 vlan response timed out".into()))?
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    if !response.status().is_success() {
        return Err(VlanDialError::OuterAuthRejected(format!(
            "HTTP {}",
            response.status()
        )));
    }
    let mut body = response.into_body();
    let buffered = tokio::time::timeout(VLAN_DIAL_TIMEOUT, read_vless_prefix(&mut body))
        .await
        .map_err(|_| VlanDialError::Connect("vless response prefix timed out".into()))??;

    Ok(Box::new(StandaloneH2VlanStream {
        body,
        buffered,
        release: 0,
        send,
        _driver: driver_guard,
    }))
}

/// Dials a standalone Hysteria2 QUIC connection and opens a `0x402` Virtual LAN stream.
pub async fn open_hysteria2_vlan_stream(
    spec: &Hysteria2Spec,
    vlan_id: &str,
    pipelined_hello: &[u8],
    protector: Option<&dyn SocketProtector>,
) -> Result<Flow, VlanDialError> {
    let recorder = protector.map(|inner| RecordingProtector {
        inner,
        failed: AtomicBool::new(false),
    });
    let protector_ref = recorder.as_ref().map(|r| r as &dyn SocketProtector);
    let client_result = tokio::time::timeout(
        VLAN_DIAL_TIMEOUT,
        Hysteria2Client::connect_with_protector(
            Hysteria2ClientConfig {
                server: spec.remote,
                server_name: spec.server_name.clone(),
                cert_pin_sha256: spec.cert_pin_sha256.clone(),
                allow_insecure: spec.allow_insecure,
                self_test: false,
                obfs_password: spec.obfs_password.clone(),
            },
            &spec.auth,
            protector_ref,
        ),
    )
    .await;
    let client = match client_result {
        Ok(Ok(client)) => client,
        Ok(Err(Hysteria2ClientError::AuthRejected)) => {
            return Err(VlanDialError::OuterAuthRejected("hysteria2 /auth".into()));
        }
        Ok(Err(err)) => {
            if recorder
                .as_ref()
                .is_some_and(|r| r.failed.load(Ordering::SeqCst))
            {
                return Err(VlanDialError::Protect(err.to_string()));
            }
            return Err(VlanDialError::Connect(err.to_string()));
        }
        Err(_) => return Err(VlanDialError::Connect("hysteria2 dial timed out".into())),
    };

    let mut stream = tokio::time::timeout(VLAN_DIAL_TIMEOUT, client.open_vlan_stream(vlan_id))
        .await
        .map_err(|_| VlanDialError::Connect("hysteria2 open_vlan_stream timed out".into()))?
        .map_err(|err| match err {
            Hysteria2ClientError::Protocol(proto) => VlanDialError::Protocol(proto.to_string()),
            other => VlanDialError::Connect(other.to_string()),
        })?;
    if !pipelined_hello.is_empty() {
        tokio::time::timeout(VLAN_DIAL_TIMEOUT, async {
            stream.write_all(pipelined_hello).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| VlanDialError::Connect("hysteria2 hello upload timed out".into()))?
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    }
    Ok(Box::new(Hysteria2VlanStream {
        _client: client,
        stream,
    }))
}

async fn dial_tcp_vlan(
    remote: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> Result<TcpStream, VlanDialError> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(10));
    let Some(protector) = protector else {
        let stream = TcpStream::connect(remote)
            .await
            .map_err(|err| VlanDialError::Connect(err.to_string()))?;
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
        stream
            .set_nodelay(true)
            .map_err(|err| VlanDialError::Connect(err.to_string()))?;
        return Ok(stream);
    };
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(remote),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    let _ = socket.set_tcp_keepalive(&keepalive);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        protector
            .protect_fd(socket.as_raw_fd(), remote.is_ipv6())
            .map_err(|err| VlanDialError::Protect(err.to_string()))?;
    }
    #[cfg(not(unix))]
    protector
        .protect_none()
        .map_err(|err| VlanDialError::Protect(err.to_string()))?;
    socket
        .set_nonblocking(true)
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    match socket.connect(&remote.into()) {
        Ok(()) => {}
        Err(err) if err.raw_os_error() == Some(libc::EINPROGRESS) => {}
        Err(err) => return Err(VlanDialError::Connect(err.to_string())),
    }
    let stream = TcpStream::from_std(socket.into())
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    stream
        .writable()
        .await
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    if let Some(err) = stream
        .take_error()
        .map_err(|err| VlanDialError::Connect(err.to_string()))?
    {
        return Err(VlanDialError::Connect(err.to_string()));
    }
    stream
        .set_nodelay(true)
        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    Ok(stream)
}

async fn send_h2_bytes(
    send: &mut h2::SendStream<Bytes>,
    mut data: Bytes,
) -> Result<(), VlanDialError> {
    while !data.is_empty() {
        send.reserve_capacity(data.len());
        let capacity = poll_fn(|cx| send.poll_capacity(cx))
            .await
            .ok_or_else(|| VlanDialError::Connect("h2 stream closed".into()))?
            .map_err(|err| VlanDialError::Connect(err.to_string()))?;
        if capacity == 0 {
            continue;
        }
        let chunk = data.split_to(capacity.min(data.len()));
        send.send_data(chunk, false)
            .map_err(|err| VlanDialError::Connect(err.to_string()))?;
    }
    Ok(())
}

async fn read_vless_prefix(body: &mut h2::RecvStream) -> Result<Bytes, VlanDialError> {
    let mut header = [0u8; 2];
    let mut header_len = 0usize;
    let mut trailing = Bytes::new();
    while header_len < 2 {
        match poll_fn(|cx| body.poll_data(cx)).await {
            None => {
                return Err(VlanDialError::Protocol(
                    "truncated VLESS response prefix".into(),
                ));
            }
            Some(Err(err)) => return Err(VlanDialError::Connect(err.to_string())),
            Some(Ok(mut chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                let mut consumed = 0usize;
                while header_len < 2 && !chunk.is_empty() {
                    header[header_len] = chunk[0];
                    header_len += 1;
                    chunk.advance(1);
                    consumed += 1;
                }
                if consumed > 0 {
                    body.flow_control()
                        .release_capacity(consumed)
                        .map_err(|err| VlanDialError::Connect(err.to_string()))?;
                }
                if !chunk.is_empty() {
                    trailing = chunk;
                }
            }
        }
    }
    if header != [0, 0] {
        return Err(VlanDialError::Protocol(format!(
            "invalid VLESS response prefix: [{}, {}]",
            header[0], header[1]
        )));
    }
    Ok(trailing)
}

struct DriverGuard(AbortHandle);

impl Drop for DriverGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StandaloneH2VlanStream {
    body: h2::RecvStream,
    buffered: Bytes,
    release: usize,
    send: h2::SendStream<Bytes>,
    _driver: DriverGuard,
}

impl AsyncRead for StandaloneH2VlanStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.buffered.is_empty() {
                let take = buf.remaining().min(this.buffered.len());
                buf.put_slice(&this.buffered[..take]);
                this.buffered.advance(take);
                this.release += take;
                if this.buffered.is_empty() {
                    let released = std::mem::take(&mut this.release);
                    this.body
                        .flow_control()
                        .release_capacity(released)
                        .map_err(io::Error::other)?;
                }
                return Poll::Ready(Ok(()));
            }
            match this.body.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, err)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if !chunk.is_empty() {
                        this.buffered = chunk;
                    }
                }
            }
        }
    }
}

impl AsyncWrite for StandaloneH2VlanStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        this.send.reserve_capacity(buf.len());
        match this.send.poll_capacity(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "h2 stream closed",
            ))),
            Poll::Ready(Some(Err(err))) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, err)))
            }
            Poll::Ready(Some(Ok(capacity))) => {
                let take = capacity.min(buf.len());
                if take == 0 {
                    return Poll::Pending;
                }
                this.send
                    .send_data(Bytes::copy_from_slice(&buf[..take]), false)
                    .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err))?;
                Poll::Ready(Ok(take))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.send
            .send_data(Bytes::new(), true)
            .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err))?;
        Poll::Ready(Ok(()))
    }
}

struct Hysteria2VlanStream {
    _client: Hysteria2Client,
    stream: Hysteria2TcpStream,
}

impl AsyncRead for Hysteria2VlanStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Hysteria2VlanStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use xp_proxy_core::XmuxSettings;
    use xp_proxy_core::socket_protect::socket_protector_fn;

    #[tokio::test]
    async fn failing_protector_aborts_reality_and_hysteria2_before_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let protector = socket_protector_fn(|_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "protect blocked",
            ))
        });

        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 32]);
        let reality_spec = RealitySpec {
            remote: addr,
            server_name: "example.com".into(),
            server_public_key: key.clone(),
            private_key: key,
            short_id: "0102".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::from_u128(1),
            xmux: XmuxSettings::default(),
        };
        let err = match open_reality_vlan_stream(
            &reality_spec,
            "home",
            b"hello",
            Some(protector.as_ref()),
        )
        .await
        {
            Ok(_) => panic!("reality must fail closed"),
            Err(err) => err,
        };
        assert!(matches!(err, VlanDialError::Protect(_)), "{err:?}");

        let hy2_spec = Hysteria2Spec {
            remote: addr,
            server_name: "example.com".into(),
            auth: "user:pass".into(),
            cert_pin_sha256: None,
            obfs_password: None,
            allow_insecure: true,
        };
        let err =
            match open_hysteria2_vlan_stream(&hy2_spec, "home", b"hello", Some(protector.as_ref()))
                .await
            {
                Ok(_) => panic!("hy2 must fail closed"),
                Err(err) => err,
            };
        assert!(matches!(err, VlanDialError::Protect(_)), "{err:?}");

        let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
        assert!(
            accepted.is_err(),
            "no TCP connection may leave on protect failure"
        );
    }
}
