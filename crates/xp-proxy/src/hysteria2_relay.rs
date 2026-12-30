//! Hysteria2 UDP datagram relay and byte-counted duplex wrapper.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UdpSocket,
    sync::{mpsc, watch},
};
use xp_proxy_core::hysteria2::{Reassembler, UdpPacket};

use crate::{hysteria2_listener::AuthState, hysteria2_target::TargetPolicy, traffic::TrafficScope};

const UDP_REASSEMBLY_CAPACITY: usize = 1024;
const UDP_REASSEMBLY_TTL: Duration = Duration::from_secs(10);
const UDP_SESSION_LIMIT: usize = 1024;
const UDP_SESSION_QUEUE: usize = 64;
const UDP_MAX_DATAGRAM: usize = 65_535;
const DEFAULT_MAX_DATAGRAM_SIZE: usize = 1200;

#[derive(Clone, Copy)]
pub(crate) enum Direction {
    Uplink,
    Downlink,
}

pub(crate) struct CountedDuplex<T> {
    inner: T,
    scope: TrafficScope,
    read_direction: Direction,
}

impl<T> CountedDuplex<T> {
    pub(crate) fn new(inner: T, scope: TrafficScope, read_direction: Direction) -> Self {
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
    address: String,
    tx: mpsc::Sender<Vec<u8>>,
}

pub(crate) async fn handle_udp(
    connection: quinn::Connection,
    auth: watch::Receiver<Option<AuthState>>,
    policy: Arc<TargetPolicy>,
    allow_loopback: bool,
) {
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
            let allow_loopback = allow_loopback || auth.self_test;
            let target = match policy
                .resolve_allowed(&reassembled.address, allow_loopback)
                .await
            {
                Ok(addrs) => match addrs.into_iter().next() {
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
            sessions.insert(
                session_id,
                UdpSession {
                    address: reassembled.address.clone(),
                    tx,
                },
            );
        }
        if let Some(session) = sessions.get(&reassembled.session_id)
            && session.address == reassembled.address
            && let Err(mpsc::error::TrySendError::Closed(_)) =
                session.tx.try_send(reassembled.payload)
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
