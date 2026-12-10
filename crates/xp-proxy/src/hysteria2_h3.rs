//! Hysteria2 stream dispatch on top of `h3-quinn`.
//!
//! Hysteria2 multiplexes HTTP/3 auth/masquerade requests and `0x401` TCP relay
//! streams on one QUIC connection. `h3` has no quic-go `StreamHijacker`, so the
//! adapter peeks the first QUIC varint of every accepted bidirectional stream:
//! non-`0x401` streams are replayed into the H3 driver, and pre-auth `0x401`
//! attempts are dropped. After auth, [`raw_accept_loop`] takes over the raw
//! QUIC streams so relays survive clients that drop their H3 driver.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};
use h3::quic::{
    BidiStream, Connection, ConnectionErrorIncoming, OpenStreams, RecvStream, SendStream,
    SendStreamUnframed, StreamErrorIncoming, StreamId, WriteBuf,
};
use h3_quinn::{
    BidiStream as QuinnBidiStream, Connection as QuinnConnection, OpenStreams as QuinnOpenStreams,
    RecvStream as QuinnRecvStream, SendStream as QuinnSendStream,
};
use quinn::{RecvStream as RawRecvStream, SendStream as RawSendStream};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::mpsc::UnboundedSender,
};
use xp_proxy_core::hysteria2::{FRAME_TYPE_TCP_REQUEST, Hysteria2Error, decode_varint};

/// One hijacked `0x401` stream, usable as a plain byte duplex.
pub(crate) struct HijackedStream {
    send: RawSendStream,
    recv: RawRecvStream,
    prefix: Bytes,
    pending: Bytes,
}

impl HijackedStream {
    fn new(send: RawSendStream, recv: RawRecvStream, prefix: Bytes) -> Self {
        Self {
            send,
            recv,
            prefix,
            pending: Bytes::new(),
        }
    }
}

impl AsyncRead for HijackedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.pending.is_empty() {
            let len = self.pending.len().min(buf.remaining());
            buf.put_slice(&self.pending[..len]);
            let _ = self.pending.split_to(len);
            return Poll::Ready(Ok(()));
        }
        if !self.prefix.is_empty() {
            let len = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..len]);
            let _ = self.prefix.split_to(len);
            return Poll::Ready(Ok(()));
        }
        match self.recv.poll_read(cx, buf.initialize_unfilled()) {
            Poll::Ready(Ok(read)) => {
                buf.advance(read);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for HijackedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match Pin::new(&mut self.send).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => Poll::Ready(Ok(written)),
            Poll::Ready(Err(error)) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.send.finish() {
            Ok(()) => Poll::Ready(Ok(())),
            Err(error) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
        }
    }
}

/// QUIC connection wrapper that keeps `0x401` streams away from H3.
pub(crate) struct H3DispatchConnection {
    inner: QuinnConnection,
    opener: DispatchOpenStreams,
    pending: Option<PeekState>,
}

impl H3DispatchConnection {
    pub(crate) fn new(inner: QuinnConnection) -> Self {
        let opener = DispatchOpenStreams {
            inner: <QuinnConnection as Connection<Bytes>>::opener(&inner),
        };
        Self {
            inner,
            opener,
            pending: None,
        }
    }
}

impl OpenStreams<Bytes> for H3DispatchConnection {
    type BidiStream = PrefixedStream;
    type SendStream = QuinnSendStream<Bytes>;

    fn poll_open_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        Poll::Ready(Err(StreamErrorIncoming::Unknown(Box::new(
            std::io::Error::other("hysteria2 server does not open bidirectional streams"),
        ))))
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.opener.poll_open_send(cx)
    }

    fn close(&mut self, code: h3::error::Code, reason: &[u8]) {
        self.opener.close(code, reason);
    }
}

#[derive(Clone)]
pub(crate) struct DispatchOpenStreams {
    inner: QuinnOpenStreams,
}

impl OpenStreams<Bytes> for DispatchOpenStreams {
    type BidiStream = PrefixedStream;
    type SendStream = QuinnSendStream<Bytes>;

    fn poll_open_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        Poll::Ready(Err(StreamErrorIncoming::Unknown(Box::new(
            std::io::Error::other("hysteria2 server does not open bidirectional streams"),
        ))))
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.inner.poll_open_send(cx)
    }

    fn close(&mut self, code: h3::error::Code, reason: &[u8]) {
        <QuinnOpenStreams as OpenStreams<Bytes>>::close(&mut self.inner, code, reason);
    }
}

impl Connection<Bytes> for H3DispatchConnection {
    type RecvStream = QuinnRecvStream;
    type OpenStreams = DispatchOpenStreams;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        <QuinnConnection as Connection<Bytes>>::poll_accept_recv(&mut self.inner, cx)
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        loop {
            if self.pending.is_none() {
                match ready!(<QuinnConnection as Connection<Bytes>>::poll_accept_bidi(
                    &mut self.inner,
                    cx
                )) {
                    Ok(stream) => self.pending = Some(PeekState::new(stream)),
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
            let peeked = match ready!(self.pending.as_mut().expect("pending").poll(cx)) {
                Ok(peeked) => peeked,
                Err(error) => {
                    self.pending = None;
                    return Poll::Ready(Err(error));
                }
            };
            let state = self.pending.take().expect("pending");
            let (send, recv) = state.stream.split();
            let recv = PrefixedRecv::new(recv, peeked.prefix);
            if peeked.frame_type == FRAME_TYPE_TCP_REQUEST {
                // TCP relay streams are accepted only after auth, by the raw
                // dispatcher. Drop pre-auth attempts without closing the QUIC
                // connection.
                continue;
            }
            return Poll::Ready(Ok(PrefixedStream { send, recv }));
        }
    }

    fn opener(&self) -> Self::OpenStreams {
        self.opener.clone()
    }
}

struct PeekState {
    stream: QuinnBidiStream<Bytes>,
    buf: BytesMut,
}

struct Peeked {
    frame_type: u64,
    prefix: Bytes,
}

impl PeekState {
    fn new(stream: QuinnBidiStream<Bytes>) -> Self {
        Self {
            stream,
            buf: BytesMut::with_capacity(8),
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<Peeked, ConnectionErrorIncoming>> {
        loop {
            match decode_varint(&self.buf) {
                Ok((frame_type, _consumed)) => {
                    let prefix = std::mem::take(&mut self.buf).freeze();
                    return Poll::Ready(Ok(Peeked { frame_type, prefix }));
                }
                Err(Hysteria2Error::PacketTooShort) => {}
                Err(error) => {
                    return Poll::Ready(Err(ConnectionErrorIncoming::InternalError(
                        error.to_string(),
                    )));
                }
            }
            if self.buf.len() >= 8 {
                return Poll::Ready(Err(ConnectionErrorIncoming::InternalError(
                    "hysteria2 stream frame type is too long".to_string(),
                )));
            }
            match self.stream.poll_data(cx) {
                Poll::Ready(Ok(Some(chunk))) => self.buf.extend_from_slice(&chunk),
                Poll::Ready(Ok(None)) => {
                    return Poll::Ready(Err(ConnectionErrorIncoming::InternalError(
                        "hysteria2 stream ended before its frame type".to_string(),
                    )));
                }
                Poll::Ready(Err(error)) => {
                    return Poll::Ready(Err(ConnectionErrorIncoming::Undefined(Arc::new(error))));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// An H3 bidirectional stream with a replayed peeked prefix.
pub(crate) struct PrefixedStream {
    send: QuinnSendStream<Bytes>,
    recv: PrefixedRecv,
}

impl SendStream<Bytes> for PrefixedStream {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(&mut self, data: T) -> Result<(), StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

impl SendStreamUnframed<Bytes> for PrefixedStream {
    fn poll_send<D: Buf>(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut D,
    ) -> Poll<Result<usize, StreamErrorIncoming>> {
        self.send.poll_send(cx, buf)
    }
}

impl RecvStream for PrefixedStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

impl BidiStream<Bytes> for PrefixedStream {
    type SendStream = QuinnSendStream<Bytes>;
    type RecvStream = PrefixedRecv;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.send, self.recv)
    }
}

/// Receive half that replays bytes consumed while peeking the frame type.
pub(crate) struct PrefixedRecv {
    prefix: Bytes,
    inner: QuinnRecvStream,
}

impl PrefixedRecv {
    fn new(inner: QuinnRecvStream, prefix: Bytes) -> Self {
        Self { prefix, inner }
    }
}

impl RecvStream for PrefixedRecv {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        if !self.prefix.is_empty() {
            return Poll::Ready(Ok(Some(std::mem::take(&mut self.prefix))));
        }
        self.inner.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.inner.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.inner.recv_id()
    }
}

/// Accepts raw bidirectional streams after auth.
///
/// Hysteria2 clients may drop their HTTP/3 driver as soon as auth completes;
/// this loop is independent of that driver and keeps accepting `0x401` relays.
pub(crate) async fn raw_accept_loop(
    connection: quinn::Connection,
    hijacked: UnboundedSender<HijackedStream>,
) {
    while let Ok((send, mut recv)) = connection.accept_bi().await {
        let mut prefix = BytesMut::with_capacity(8);
        let frame_type = loop {
            match decode_varint(&prefix) {
                Ok((frame_type, _)) => break Some(frame_type),
                Err(Hysteria2Error::PacketTooShort) if prefix.len() < 8 => {}
                Err(_) => break None,
            }
            let mut buffer = [0u8; 8];
            match recv.read(&mut buffer).await {
                Ok(Some(read)) if read > 0 => prefix.extend_from_slice(&buffer[..read]),
                _ => break None,
            }
        };
        if frame_type != Some(FRAME_TYPE_TCP_REQUEST) {
            continue;
        }
        if hijacked
            .send(HijackedStream::new(send, recv, prefix.freeze()))
            .is_err()
        {
            break;
        }
    }
}
