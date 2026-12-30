//! Multiplexed HTTP/2 REALITY transport pool with lock-free dialing and immediate drain eviction.

use super::{Flow, RealitySpec, StreamDialer, Target, dial_tcp};
use crate::keys::reality_material;
use crate::reality_tls;
use anyhow::{Result as AnyResult, anyhow};
use bytes::{Buf, Bytes};
use std::{
    future::poll_fn,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, Notify},
};
use xp_proxy_core::{
    reality::RealityClientHelloConfig, socket_protect::SocketProtector, vless::encode_tcp_request,
};

/// Bounds one REALITY dial so a blackholed upstream cannot pin a pool slot indefinitely.
const REALITY_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounds one chained REALITY dial (two hops of TCP/TLS handshake).
const REALITY_CHAINED_DIAL_TIMEOUT: Duration = Duration::from_secs(8);
/// Bounds waiting for a stream slot when every connection is saturated.
const REALITY_LEASE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Transport {
    pub(super) sender: h2::client::SendRequest<Bytes>,
    pub(super) active: AtomicUsize,
    pub(super) requests: AtomicUsize,
    pub(super) created: Instant,
    pub(super) dead: Arc<AtomicBool>,
    pub(super) driver: tokio::task::AbortHandle,
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

pub(super) struct Lease {
    pub(super) transport: Arc<Transport>,
    pub(super) notify: Arc<Notify>,
    pub(super) reused: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.transport.active.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// Releases a reserved dial slot even if the caller is cancelled or times out mid-handshake.
struct DialGuard {
    dialing: Arc<AtomicUsize>,
    notify: Arc<Notify>,
    armed: bool,
}

impl DialGuard {
    fn new(dialing: Arc<AtomicUsize>, notify: Arc<Notify>) -> Self {
        Self {
            dialing,
            notify,
            armed: true,
        }
    }

    fn finish(mut self) {
        self.armed = false;
        self.dialing.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl Drop for DialGuard {
    fn drop(&mut self) {
        if self.armed {
            self.dialing.fetch_sub(1, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }
}

pub(super) struct RealityPool {
    spec: RealitySpec,
    protector: Option<Arc<dyn SocketProtector>>,
    dialer: Option<Arc<dyn StreamDialer>>,
    dial_target: Option<Target>,
    public_key: [u8; 32],
    private_key: [u8; 32],
    short_id: Vec<u8>,
    pub(super) transports: Mutex<Vec<Arc<Transport>>>,
    dialing: Arc<AtomicUsize>,
    pub(super) notify: Arc<Notify>,
    #[cfg(test)]
    pub(super) wait_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(super) lease_timeout_override: std::sync::Mutex<Option<Duration>>,
}

impl RealityPool {
    pub(super) fn new(
        spec: RealitySpec,
        protector: Option<Arc<dyn SocketProtector>>,
    ) -> AnyResult<Self> {
        let material = reality_material(&spec.server_public_key, &spec.private_key, &spec.short_id)
            .map_err(|error| anyhow!("{error}"))?;
        xp_proxy_core::XhttpConfig {
            path: spec.path.clone(),
            mode: "stream-one".into(),
            xmux: spec.xmux.clone(),
        }
        .validate()
        .map_err(anyhow::Error::msg)?;
        Ok(Self {
            spec,
            protector,
            dialer: None,
            dial_target: None,
            public_key: material.public_key,
            private_key: material.private_key,
            short_id: material.short_id,
            transports: Mutex::new(Vec::new()),
            dialing: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            wait_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            lease_timeout_override: std::sync::Mutex::new(None),
        })
    }

    pub(super) fn with_dialer(
        mut self,
        dialer: Option<Arc<dyn StreamDialer>>,
        dial_target: Option<Target>,
    ) -> Self {
        self.dialer = dialer;
        self.dial_target = dial_target;
        self
    }

    pub(super) fn reusable(&self, transport: &Transport) -> bool {
        let settings = &self.spec.xmux;
        let requests = transport.requests.load(Ordering::SeqCst);
        !transport.dead.load(Ordering::SeqCst)
            && (settings.h_max_request_times == 0
                || requests < settings.h_max_request_times as usize)
            && (settings.c_max_reuse_times == 0 || requests < settings.c_max_reuse_times as usize)
            && (settings.h_max_reusable_secs == 0
                || transport.created.elapsed().as_secs() < settings.h_max_reusable_secs as u64)
    }

    fn effective_lease_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(override_timeout) = *self.lease_timeout_override.lock().unwrap() {
            return override_timeout;
        }
        REALITY_LEASE_TIMEOUT
    }

    pub(super) async fn lease(&self) -> AnyResult<Lease> {
        let deadline = Instant::now() + self.effective_lease_timeout();
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking capacity: releases can precede our first poll.
            notified.as_mut().enable();
            let mut transports = self.transports.lock().await;
            // Evict draining/dead transports immediately: existing Leases retain Arc<Transport>,
            // so in-flight streams finish unaffected while connection slots reopen right away.
            transports.retain(|t| self.reusable(t));
            let limit = self.spec.xmux.max_concurrency as usize;
            let available = transports
                .iter()
                .filter(|t| limit == 0 || t.active.load(Ordering::SeqCst) < limit)
                .min_by_key(|t| t.active.load(Ordering::SeqCst))
                .cloned();
            if let Some(transport) = available {
                transport.active.fetch_add(1, Ordering::SeqCst);
                transport.requests.fetch_add(1, Ordering::SeqCst);
                return Ok(Lease {
                    transport,
                    notify: self.notify.clone(),
                    reused: true,
                });
            }
            if transports.len() + self.dialing.load(Ordering::SeqCst)
                < self.spec.xmux.max_connections as usize
            {
                self.dialing.fetch_add(1, Ordering::SeqCst);
                let guard = DialGuard::new(Arc::clone(&self.dialing), Arc::clone(&self.notify));
                // Never hold `transports` across the network handshake.
                drop(transports);
                let dial_timeout = if self.dialer.is_some() {
                    REALITY_CHAINED_DIAL_TIMEOUT
                } else {
                    REALITY_DIAL_TIMEOUT
                };
                let dialed = tokio::time::timeout(dial_timeout, self.dial_transport()).await;
                let transport = match dialed {
                    Ok(Ok(transport)) => Arc::new(transport),
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        return Err(anyhow!("reality dial timed out after {:?}", dial_timeout));
                    }
                };
                transport.active.fetch_add(1, Ordering::SeqCst);
                transport.requests.fetch_add(1, Ordering::SeqCst);
                self.transports.lock().await.push(Arc::clone(&transport));
                guard.finish();
                return Ok(Lease {
                    transport,
                    notify: self.notify.clone(),
                    reused: false,
                });
            }
            drop(transports);
            #[cfg(test)]
            {
                let hook = self.wait_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                return Err(anyhow!(
                    "reality pool saturated (timed out waiting for stream slot)"
                ));
            }
        }
    }

    async fn dial_transport(&self) -> AnyResult<Transport> {
        let stream: Flow = if let Some(dialer) = &self.dialer {
            let hop_target = self.dial_target.clone().unwrap_or_else(|| {
                Target::new(self.spec.remote.ip().to_string(), self.spec.remote.port())
            });
            dialer
                .dial(hop_target)
                .await
                .map_err(|error| anyhow!("{error}"))?
        } else {
            Box::new(dial_tcp(self.spec.remote, self.protector.as_deref()).await?)
        };
        let tls = reality_tls::connect(
            stream,
            RealityClientHelloConfig {
                server_name: self.spec.server_name.clone(),
                server_public_key: self.public_key,
                short_id: self.short_id.clone(),
                unix_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as u32,
                version: [1, 8, 0, 0],
                alpn: vec!["h2".into()],
            },
            self.private_key,
        )
        .await?;
        let (sender, mut connection) = h2::client::Builder::new()
            .initial_window_size(256 * 1024)
            .initial_connection_window_size(1024 * 1024)
            .handshake(tls)
            .await?;
        let dead = Arc::new(AtomicBool::new(false));
        let driver_dead = dead.clone();
        let notify = self.notify.clone();
        let period = self.spec.xmux.h_keep_alive_period;
        let mut ping = if period > 0 {
            connection.ping_pong()
        } else {
            None
        };
        let driver = tokio::spawn(async move {
            let heartbeat = async move {
                if let Some(ref mut ping) = ping {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(period as u64)).await;
                        tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            ping.ping(h2::Ping::opaque()),
                        )
                        .await??;
                    }
                } else {
                    std::future::pending::<()>().await;
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            };
            tokio::select! { _ = &mut connection => {}, _ = heartbeat => {} }
            driver_dead.store(true, Ordering::SeqCst);
            notify.notify_waiters();
        })
        .abort_handle();
        Ok(Transport {
            sender,
            active: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
            created: Instant::now(),
            dead,
            driver,
        })
    }

    pub(super) async fn connect(&self, target: &Target) -> AnyResult<H2Flow> {
        for attempt in 0..2 {
            let lease = self.lease().await?;
            match self.try_open_h2_stream(&lease, target).await {
                Ok((response, send)) => {
                    let dead = lease.transport.dead.clone();
                    let notify = self.notify.clone();
                    return Ok(H2Flow {
                        read: H2Read {
                            response: Some(response),
                            body: None,
                            buffered: Bytes::new(),
                            release: 0,
                            header: [0; 2],
                            header_len: 0,
                            dead,
                            notify,
                        },
                        write: H2Write { send },
                        _lease: lease,
                    });
                }
                Err(error) => {
                    lease.transport.dead.store(true, Ordering::SeqCst);
                    self.notify.notify_waiters();
                    if attempt == 0 && lease.reused {
                        drop(lease);
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        Err(anyhow!("reality connect failed after retry"))
    }

    async fn try_open_h2_stream(
        &self,
        lease: &Lease,
        target: &Target,
    ) -> AnyResult<(h2::client::ResponseFuture, h2::SendStream<Bytes>)> {
        let mut sender =
            tokio::time::timeout(REALITY_DIAL_TIMEOUT, lease.transport.sender.clone().ready())
                .await
                .map_err(|_| anyhow!("h2 sender ready timed out"))??;
        let uri = format!(
            "https://{}{}/?x_padding={}",
            self.spec.server_name,
            self.spec.path.trim_end_matches('/'),
            "x".repeat(100)
        );
        let request = http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/octet-stream")
            .body(())?;
        let (response, mut send) = sender.send_request(request, false)?;
        let header = encode_tcp_request(self.spec.uuid, (target.bare_host(), target.port), &[])?;
        tokio::time::timeout(
            REALITY_DIAL_TIMEOUT,
            send_bytes(&mut send, Bytes::from(header)),
        )
        .await
        .map_err(|_| anyhow!("h2 header upload timed out"))??;
        Ok((response, send))
    }
}

async fn send_bytes(send: &mut h2::SendStream<Bytes>, mut data: Bytes) -> AnyResult<()> {
    while !data.is_empty() {
        send.reserve_capacity(data.len());
        let capacity = poll_fn(|cx| send.poll_capacity(cx))
            .await
            .ok_or_else(|| anyhow!("H2 stream closed"))??;
        if capacity == 0 {
            continue;
        }
        let chunk = data.split_to(capacity.min(data.len()));
        send.send_data(chunk, false)?;
    }
    Ok(())
}

/// One multiplexed H2 request/response pair exposed as a byte stream.
pub(super) struct H2Flow {
    pub(super) read: H2Read,
    pub(super) write: H2Write,
    _lease: Lease,
}

pub(super) struct H2Read {
    /// Resolved on the first read so a request can upload before the peer answers.
    response: Option<h2::client::ResponseFuture>,
    body: Option<h2::RecvStream>,
    buffered: Bytes,
    release: usize,
    /// VLESS response header, consumed before any payload is exposed.
    header: [u8; 2],
    header_len: usize,
    dead: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl H2Read {
    fn check_h2_conn_error(&self, error: &h2::Error) {
        if error.is_go_away() || error.is_io() {
            self.dead.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }

    /// Waits for the HTTP response and installs its body exactly once.
    fn poll_response(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(response) = self.response.as_mut() else {
            return Poll::Ready(Err(io::Error::other("H2 response was already consumed")));
        };
        match Pin::new(response).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                self.check_h2_conn_error(&error);
                self.response = None;
                Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)))
            }
            Poll::Ready(Ok(response)) => {
                self.response = None;
                if !response.status().is_success() {
                    return Poll::Ready(Err(io::Error::other(format!(
                        "remote XHTTP request returned {}",
                        response.status()
                    ))));
                }
                self.body = Some(response.into_body());
                Poll::Ready(Ok(()))
            }
        }
    }

    /// Consumes and validates the two-byte VLESS response header.
    fn poll_header(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.header_len < 2 {
            let Some(body) = self.body.as_mut() else {
                return Poll::Ready(Err(io::Error::other("H2 body missing before the header")));
            };
            match body.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated VLESS response header",
                    )));
                }
                Poll::Ready(Some(Err(error))) => {
                    self.check_h2_conn_error(&error);
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)));
                }
                Poll::Ready(Some(Ok(mut chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let mut consumed = 0;
                    while self.header_len < 2 && !chunk.is_empty() {
                        self.header[self.header_len] = chunk[0];
                        self.header_len += 1;
                        chunk.advance(1);
                        consumed += 1;
                    }
                    if consumed > 0 {
                        body.flow_control()
                            .release_capacity(consumed)
                            .map_err(io::Error::other)?;
                    }
                    if !chunk.is_empty() {
                        self.buffered = chunk;
                    }
                }
            }
        }
        if self.header != [0, 0] {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid VLESS response header",
            )));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for H2Read {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.body.is_none() {
            match this.poll_response(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        if this.header_len < 2 {
            match this.poll_header(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let H2Read {
            body,
            buffered,
            release,
            dead,
            notify,
            ..
        } = this;
        let body = body.as_mut().expect("the body is installed before payload");
        loop {
            if !buffered.is_empty() {
                let take = buf.remaining().min(buffered.len());
                buf.put_slice(&buffered[..take]);
                buffered.advance(take);
                *release += take;
                if buffered.is_empty() {
                    let released = std::mem::take(release);
                    body.flow_control()
                        .release_capacity(released)
                        .map_err(io::Error::other)?;
                }
                return Poll::Ready(Ok(()));
            }
            match body.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(error))) => {
                    if error.is_go_away() || error.is_io() {
                        dead.store(true, Ordering::SeqCst);
                        notify.notify_waiters();
                    }
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    *buffered = chunk;
                }
            }
        }
    }
}

pub(super) struct H2Write {
    send: h2::SendStream<Bytes>,
}

impl AsyncWrite for H2Write {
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
            Poll::Ready(Some(Err(error))) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, error)))
            }
            Poll::Ready(Some(Ok(capacity))) => {
                let take = capacity.min(buf.len());
                if take == 0 {
                    return Poll::Pending;
                }
                this.send
                    .send_data(Bytes::copy_from_slice(&buf[..take]), false)
                    .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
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
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for H2Flow {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().read).poll_read(cx, buf)
    }
}

impl AsyncWrite for H2Flow {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().write).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_shutdown(cx)
    }
}
