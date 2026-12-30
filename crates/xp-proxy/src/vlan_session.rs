//! Virtual LAN handshake and bidirectional frame pump for XHTTP `0x04` and Hysteria2 `0x402`.

use std::{
    convert::Infallible,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes};
use hyper::body::{Body as _, Frame, Incoming};
use tokio::{
    io::{AsyncRead, AsyncWriteExt, ReadBuf},
    sync::{OwnedSemaphorePermit, mpsc, watch},
    time::{Instant, MissedTickBehavior},
};
use xp_proxy_core::{
    hysteria2::read_vlan_stream_header,
    vlan_auth::{VlanAuthContext, random_nonce, verify_auth_transcript},
    vlan_wire::{
        ClientHello, ERROR_PROTOCOL_ERROR, FRAME_CLIENT_AUTH, FRAME_CLIENT_HELLO,
        FRAME_ERROR_CLOSE, FRAME_L3_PACKET, FRAME_PING, FRAME_PONG, FRAME_SERVER_CHALLENGE,
        FRAME_SERVER_READY, ServerReady, VLAN_HANDSHAKE_MAX_FRAME_LEN, VLAN_IDLE_TIMEOUT_SECS,
        VLAN_KEEPALIVE_SECS, decode_client_auth, decode_ping_pong, encode_error_close,
        encode_ping_pong, encode_vlan_frame, read_vlan_frame,
    },
};
use xp_transport::hysteria2_h3::HijackedStream;

use crate::{
    hysteria2_listener::AuthState,
    traffic::TrafficScope,
    vlan_hub::{OutboundCommand, VlanHubRegistry},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HY2_PRE_AUTH_VLAN_STREAMS: usize = 4;
const MAX_HY2_POST_AUTH_VLAN_HANDSHAKES: usize = 16;

/// AsyncRead adapter that drains pipelined request bytes before reading HTTP/2 body frames.
pub(crate) struct H2VlanReader {
    pending: Bytes,
    body: Incoming,
}

impl H2VlanReader {
    pub(crate) fn new(pending: Bytes, body: Incoming) -> Self {
        Self { pending, body }
    }
}

impl AsyncRead for H2VlanReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        while self.pending.is_empty() {
            match Pin::new(&mut self.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => self.pending = data,
                    Err(_) => {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "XHTTP VLAN stream contained a non-data frame",
                        )));
                    }
                },
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(std::io::Error::other(error.to_string())));
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let take = self.pending.len().min(buf.remaining());
        buf.put_slice(&self.pending[..take]);
        self.pending.advance(take);
        Poll::Ready(Ok(()))
    }
}

/// Frame writer shared by HTTP/2 response bodies and Hysteria2 QUIC streams.
pub(crate) enum VlanWriter {
    H2(mpsc::Sender<Result<Frame<Bytes>, Infallible>>),
    Io(tokio::io::WriteHalf<HijackedStream>),
}

impl VlanWriter {
    async fn write_frame(
        &mut self,
        frame_type: u8,
        src_slot: u32,
        dst_slot: u32,
        payload: &[u8],
    ) -> Result<(), ()> {
        let encoded = encode_vlan_frame(frame_type, src_slot, dst_slot, payload).map_err(|_| ())?;
        match self {
            Self::H2(sender) => sender
                .send(Ok(Frame::data(Bytes::from(encoded))))
                .await
                .map_err(|_| ()),
            Self::Io(writer) => {
                writer.write_all(&encoded).await.map_err(|_| ())?;
                writer.flush().await.map_err(|_| ())
            }
        }
    }

    async fn shutdown(self) {
        if let Self::Io(mut writer) = self {
            let _ = writer.shutdown().await;
        }
    }
}

struct SessionGuard {
    hub: Arc<VlanHubRegistry>,
    vlan_id: String,
    peer_key: [u8; 32],
    session_id: u64,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.hub
            .unregister_session(&self.vlan_id, &self.peer_key, self.session_id);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_vlan_stream<R>(
    mut reader: R,
    mut writer: VlanWriter,
    outer_vlan_id: String,
    user_id: String,
    endpoint_id: String,
    scope: TrafficScope,
    vlan_hub: Arc<VlanHubRegistry>,
    unauth_permit: Option<OwnedSemaphorePermit>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let Some(frame) = read_vlan_frame(&mut reader, VLAN_HANDSHAKE_MAX_FRAME_LEN)
            .await
            .map_err(|_| ERROR_PROTOCOL_ERROR)?
        else {
            return Err("");
        };
        if frame.frame_type != FRAME_CLIENT_HELLO {
            return Err(ERROR_PROTOCOL_ERROR);
        }
        let hello = ClientHello::decode(&frame.payload).map_err(|_| ERROR_PROTOCOL_ERROR)?;
        if hello.vlan_id != outer_vlan_id {
            return Err(ERROR_PROTOCOL_ERROR);
        }
        let admission = vlan_hub.check_peer_admission(
            &outer_vlan_id,
            &hello.peer_public_key,
            &user_id,
            &endpoint_id,
        )?;
        let server_nonce = random_nonce().map_err(|_| ERROR_PROTOCOL_ERROR)?;
        writer
            .write_frame(FRAME_SERVER_CHALLENGE, 0, 0, &server_nonce)
            .await
            .map_err(|_| "")?;
        let Some(auth_frame) = read_vlan_frame(&mut reader, VLAN_HANDSHAKE_MAX_FRAME_LEN)
            .await
            .map_err(|_| ERROR_PROTOCOL_ERROR)?
        else {
            return Err("");
        };
        if auth_frame.frame_type != FRAME_CLIENT_AUTH {
            return Err(ERROR_PROTOCOL_ERROR);
        }
        let signature =
            decode_client_auth(&auth_frame.payload).map_err(|_| ERROR_PROTOCOL_ERROR)?;
        let ctx = VlanAuthContext {
            cluster_id: &admission.cluster_id,
            hub_node_id: &admission.hub_node_id,
            endpoint_id: &endpoint_id,
            vlan_id: &outer_vlan_id,
            user_id: &user_id,
            peer_public_key: &hello.peer_public_key,
            client_nonce: &hello.client_nonce,
            server_nonce: &server_nonce,
        };
        verify_auth_transcript(&ctx, &signature).map_err(|_| ERROR_PROTOCOL_ERROR)?;
        let registered = vlan_hub.register_session(
            &outer_vlan_id,
            hello.peer_public_key,
            &user_id,
            &endpoint_id,
        )?;
        let ready = ServerReady {
            assigned_peer_slot_id: registered.slot_id,
            payload_mtu: registered.payload_mtu,
            keepalive_secs: VLAN_KEEPALIVE_SECS,
        };
        writer
            .write_frame(FRAME_SERVER_READY, 0, registered.slot_id, &ready.encode())
            .await
            .map_err(|_| "")?;
        Ok((hello.peer_public_key, registered))
    })
    .await;

    drop(unauth_permit);

    let (peer_key, registered) = match handshake {
        Ok(Ok(ok)) => ok,
        Ok(Err("")) | Err(_) => {
            writer.shutdown().await;
            return;
        }
        Ok(Err(reason)) => {
            if let Ok(payload) = encode_error_close(reason) {
                let _ = writer.write_frame(FRAME_ERROR_CLOSE, 0, 0, &payload).await;
            }
            writer.shutdown().await;
            return;
        }
    };

    let _guard = SessionGuard {
        hub: vlan_hub.clone(),
        vlan_id: outer_vlan_id.clone(),
        peer_key,
        session_id: registered.session_id,
    };
    let slot_id = registered.slot_id;
    let payload_mtu = usize::from(registered.payload_mtu);
    let queue = registered.queue;
    let writer_queue = queue.clone();
    let writer_hub = vlan_hub.clone();
    let dst_scope = scope.clone();
    let (writer_done_tx, mut writer_done_rx) = watch::channel(false);

    let writer_task = tokio::spawn(async move {
        loop {
            match writer_queue.next_command().await {
                OutboundCommand::ErrorClose(reason) => {
                    if let Ok(payload) = encode_error_close(reason) {
                        let _ = writer.write_frame(FRAME_ERROR_CLOSE, 0, 0, &payload).await;
                    }
                    break;
                }
                OutboundCommand::CloseSilent => break,
                OutboundCommand::Pong(token) => {
                    if writer
                        .write_frame(FRAME_PONG, 0, slot_id, &encode_ping_pong(token))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                OutboundCommand::Ping(token) => {
                    if writer
                        .write_frame(FRAME_PING, 0, slot_id, &encode_ping_pong(token))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                OutboundCommand::L3Packet(packet) => {
                    let payload_len = packet.payload.len() as u64;
                    if writer
                        .write_frame(
                            FRAME_L3_PACKET,
                            packet.src_slot,
                            packet.dst_slot,
                            &packet.payload,
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                    // Charge only forwarded L3 payload bytes after the write succeeds.
                    packet.src_scope.add_uplink(payload_len);
                    dst_scope.add_downlink(payload_len);
                    writer_hub
                        .metrics()
                        .l3_forwarded_frames
                        .fetch_add(1, Ordering::Relaxed);
                    writer_hub
                        .metrics()
                        .l3_forwarded_bytes
                        .fetch_add(payload_len, Ordering::Relaxed);
                }
            }
        }
        writer.shutdown().await;
        let _ = writer_done_tx.send(true);
    });

    let mut keepalive = tokio::time::interval(Duration::from_secs(u64::from(VLAN_KEEPALIVE_SECS)));
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    keepalive.tick().await;
    let idle_window = Duration::from_secs(VLAN_IDLE_TIMEOUT_SECS);
    let mut last_rx = Instant::now();
    let mut ping_seq: u64 = 1;

    loop {
        let idle_sleep = tokio::time::sleep_until(last_rx + idle_window);
        tokio::select! {
            _ = writer_done_rx.wait_for(|done| *done) => break,
            _ = keepalive.tick() => {
                queue.push_ping(ping_seq);
                ping_seq = ping_seq.wrapping_add(1);
            }
            _ = idle_sleep => {
                queue.close_silent();
                break;
            }
            frame = read_vlan_frame(&mut reader, payload_mtu) => {
                match frame {
                    Ok(Some(frame)) => {
                        last_rx = Instant::now();
                        match frame.frame_type {
                            FRAME_L3_PACKET => {
                                vlan_hub.forward_l3_packet(
                                    &outer_vlan_id,
                                    &peer_key,
                                    slot_id,
                                    &scope,
                                    frame.payload,
                                );
                            }
                            FRAME_PING => {
                                if let Ok(token) = decode_ping_pong(&frame.payload) {
                                    queue.push_pong(token);
                                }
                            }
                            FRAME_PONG => {}
                            FRAME_ERROR_CLOSE => {
                                queue.close_silent();
                                break;
                            }
                            _ => {
                                vlan_hub
                                    .metrics()
                                    .malformed_dropped
                                    .fetch_add(1, Ordering::Relaxed);
                                queue.close_with_error(ERROR_PROTOCOL_ERROR);
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        queue.close_silent();
                        break;
                    }
                    Err(_) => {
                        vlan_hub
                            .metrics()
                            .malformed_dropped
                            .fetch_add(1, Ordering::Relaxed);
                        queue.close_with_error(ERROR_PROTOCOL_ERROR);
                        break;
                    }
                }
            }
        }
    }

    let _ = tokio::time::timeout(WRITER_DRAIN_TIMEOUT, writer_task).await;
}

/// Consumes hijacked `0x402` streams on one Hysteria2 QUIC connection.
///
/// Pre-`/auth` streams are capped at 4 and held until `/auth` completes (bounded by
/// `handshake_deadline`) so a stream opened right after `233` is never dropped in a race.
pub(crate) async fn serve_hysteria2_vlan_streams(
    mut vlan_rx: mpsc::Receiver<HijackedStream>,
    mut auth_rx: watch::Receiver<Option<AuthState>>,
    handshake_deadline: Instant,
    endpoint_id: String,
    vlan_hub: Arc<VlanHubRegistry>,
) {
    let mut pending: Vec<HijackedStream> = Vec::with_capacity(MAX_HY2_PRE_AUTH_VLAN_STREAMS);
    let auth = loop {
        tokio::select! {
            biased;
            result = tokio::time::timeout_at(
                handshake_deadline,
                auth_rx.wait_for(|state| state.is_some()),
            ) => {
                match result {
                    Ok(Ok(guard)) => break guard.clone(),
                    _ => {
                        for mut stream in pending {
                            stream.reset(0);
                        }
                        return;
                    }
                }
            }
            incoming = vlan_rx.recv() => {
                let Some(mut stream) = incoming else {
                    return;
                };
                if pending.len() >= MAX_HY2_PRE_AUTH_VLAN_STREAMS {
                    stream.reset(0);
                    continue;
                }
                pending.push(stream);
            }
        }
    };
    let Some(auth) = auth else {
        for mut stream in pending {
            stream.reset(0);
        }
        return;
    };
    if auth.self_test {
        for mut stream in pending {
            stream.reset(0);
        }
        return;
    }
    let unauth_permits = Arc::new(tokio::sync::Semaphore::new(
        MAX_HY2_POST_AUTH_VLAN_HANDSHAKES,
    ));
    for stream in pending {
        spawn_hy2_vlan_stream(
            stream,
            auth.clone(),
            endpoint_id.clone(),
            vlan_hub.clone(),
            unauth_permits.clone(),
        );
    }
    while let Some(stream) = vlan_rx.recv().await {
        spawn_hy2_vlan_stream(
            stream,
            auth.clone(),
            endpoint_id.clone(),
            vlan_hub.clone(),
            unauth_permits.clone(),
        );
    }
}

fn spawn_hy2_vlan_stream(
    mut stream: HijackedStream,
    auth: AuthState,
    endpoint_id: String,
    vlan_hub: Arc<VlanHubRegistry>,
    unauth_permits: Arc<tokio::sync::Semaphore>,
) {
    let Ok(permit) = unauth_permits.try_acquire_owned() else {
        stream.reset(0);
        return;
    };
    tokio::spawn(async move {
        let outer_vlan_id =
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_vlan_stream_header(&mut stream))
                .await
            {
                Ok(Ok(vlan_id)) => vlan_id,
                _ => {
                    stream.reset(0);
                    return;
                }
            };
        let (reader, writer) = tokio::io::split(stream);
        serve_vlan_stream(
            reader,
            VlanWriter::Io(writer),
            outer_vlan_id,
            auth.user_id,
            endpoint_id,
            auth.scope,
            vlan_hub,
            Some(permit),
        )
        .await;
    });
}
