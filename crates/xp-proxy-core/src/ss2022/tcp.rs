//! Shadowsocks 2022 TCP server and client sessions.
//!
//! Wire layout follows sip022 / the reference `shadowsocks` implementation:
//!
//! ```text
//! request  = salt | EIH | AEAD(type, timestamp, data_len)
//!          | AEAD(address, padding_len, padding, payload)
//! response = salt | AEAD(type, timestamp, request_salt, data_len) | AEAD(payload)
//! chunk    = AEAD(data_len) | AEAD(payload)
//! ```
//!
//! The identity subkey, header framing and sip022 `u16` chunk bound are implemented here;
//! the stream cipher itself is `shadowsocks_crypto::v2::tcp::TcpCipher`.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use shadowsocks_crypto::{CipherKind, v2::tcp::TcpCipher};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::SsAddress;
use super::{
    ClientConfig, EIH_LEN, MAX_TCP_CHUNK, PSK_LEN, SALT_LEN, ServerConfig, Ss2022Error, TAG_LEN,
    UserIndex, codec, eih, random,
};

const METHOD: CipherKind = CipherKind::AEAD2022_BLAKE3_AES_128_GCM;
/// AEAD header plaintext: type + timestamp + data length.
const HEADER_PLAIN_LEN: usize = 1 + 8 + 2;
const CLIENT_STREAM_TYPE: u8 = 0;
const SERVER_STREAM_TYPE: u8 = 1;

/// Accept one SS2022 TCP connection and authenticate its first chunk.
pub async fn accept_tcp<S>(
    stream: S,
    cfg: &ServerConfig,
    replay: &super::ReplayCache,
) -> Result<TcpServerSession<S>, Ss2022Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let index = UserIndex::build(cfg);
    accept_tcp_with_index(stream, cfg, &index, replay).await
}

/// Accept using a prebuilt [`UserIndex`].
pub async fn accept_tcp_with_index<S>(
    stream: S,
    cfg: &ServerConfig,
    index: &UserIndex,
    replay: &super::ReplayCache,
) -> Result<TcpServerSession<S>, Ss2022Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    accept_tcp_at(stream, cfg, index, replay, random::now_secs()).await
}

pub(crate) async fn accept_tcp_at<S>(
    mut stream: S,
    cfg: &ServerConfig,
    index: &UserIndex,
    replay: &super::ReplayCache,
    now: u64,
) -> Result<TcpServerSession<S>, Ss2022Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut salt = [0u8; SALT_LEN];
    stream.read_exact(&mut salt).await?;
    let mut eih = [0u8; EIH_LEN];
    stream.read_exact(&mut eih).await?;
    let hash = eih::decrypt_tcp(&cfg.server_psk, &salt, &eih)?;
    let user = index.lookup(cfg, &hash).ok_or(Ss2022Error::UnknownUser)?;
    let user_id = user.user_id.clone();
    let user_psk = user.psk;

    let mut cipher = TcpCipher::new(METHOD, &user_psk, &salt);
    let mut header = [0u8; HEADER_PLAIN_LEN + TAG_LEN];
    stream.read_exact(&mut header).await?;
    if !cipher.decrypt_packet(&mut header) {
        return Err(Ss2022Error::DecryptHeader);
    }
    if header[0] != CLIENT_STREAM_TYPE {
        return Err(Ss2022Error::InvalidStreamType);
    }
    let timestamp = u64::from_be_bytes(
        header[1..9]
            .try_into()
            .map_err(|_| Ss2022Error::PacketTooShort)?,
    );
    if !random::timestamp_valid(timestamp, now) {
        return Err(Ss2022Error::InvalidTimestamp);
    }
    let data_len = u16::from_be_bytes([header[9], header[10]]) as usize;
    if data_len > MAX_TCP_CHUNK {
        return Err(Ss2022Error::ChunkTooLarge);
    }
    // Only a successfully decrypted header may enter the replay cache.
    if !replay.check_and_insert(&salt) {
        return Err(Ss2022Error::ReplayDetected);
    }

    let mut data = vec![0u8; data_len + TAG_LEN];
    stream.read_exact(&mut data).await?;
    if !cipher.decrypt_packet(&mut data) {
        return Err(Ss2022Error::DecryptData);
    }
    data.truncate(data_len);

    let (target, mut pos) = SsAddress::read_from(&data)?;
    let padding_len = codec::get_u16(&data, &mut pos)? as usize;
    pos = pos
        .checked_add(padding_len)
        .ok_or(Ss2022Error::InvalidPadding)?;
    if pos > data.len() {
        return Err(Ss2022Error::InvalidPadding);
    }
    let initial_payload = data[pos..].to_vec();

    let write_salt = random::random_salt()?;
    let write_cipher = TcpCipher::new(METHOD, &user_psk, &write_salt);
    Ok(TcpServerSession {
        inner: TcpSession {
            stream,
            read_cipher: Some(cipher),
            write_cipher,
            user_psk,
            server_side: true,
            write_header_sent: false,
            write_salt,
            request_salt: salt,
            inbuf: Vec::new(),
            read_buf: initial_payload,
            read_pos: 0,
            outbuf: Vec::new(),
            out_pos: 0,
            pending_accepted: 0,
            pending_chunk_size: None,
        },
        user_id,
        target,
    })
}

/// Open one SS2022 TCP client session and send the request header.
pub async fn connect_tcp<S>(
    stream: S,
    cfg: &ClientConfig,
    target: &SsAddress,
) -> Result<TcpClientSession<S>, Ss2022Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    connect_tcp_at(stream, cfg, target, random::now_secs()).await
}

pub(crate) async fn connect_tcp_at<S>(
    mut stream: S,
    cfg: &ClientConfig,
    target: &SsAddress,
    now: u64,
) -> Result<TcpClientSession<S>, Ss2022Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let salt = random::random_salt()?;
    let mut cipher = TcpCipher::new(METHOD, &cfg.user_psk, &salt);
    let eih = eih::encrypt_tcp(&cfg.server_psk, &salt, &cfg.user_psk)?;

    let mut address = Vec::new();
    target.write_to(&mut address)?;
    let padding = random::handshake_padding()?;
    let data_len = address.len() + 2 + padding;
    let data_len = u16::try_from(data_len).map_err(|_| Ss2022Error::ChunkTooLarge)? as usize;

    let mut header = Vec::with_capacity(HEADER_PLAIN_LEN + TAG_LEN);
    header.push(CLIENT_STREAM_TYPE);
    header.extend_from_slice(&now.to_be_bytes());
    header.extend_from_slice(&(data_len as u16).to_be_bytes());
    header.resize(HEADER_PLAIN_LEN + TAG_LEN, 0);
    cipher.encrypt_packet(&mut header);

    let mut data = Vec::with_capacity(data_len + TAG_LEN);
    data.extend_from_slice(&address);
    data.extend_from_slice(&(padding as u16).to_be_bytes());
    data.resize(data_len, 0);
    data.resize(data_len + TAG_LEN, 0);
    cipher.encrypt_packet(&mut data);

    let mut request = Vec::with_capacity(SALT_LEN + EIH_LEN + header.len() + data.len());
    request.extend_from_slice(&salt);
    request.extend_from_slice(&eih);
    request.extend_from_slice(&header);
    request.extend_from_slice(&data);
    stream.write_all(&request).await?;
    stream.flush().await?;

    Ok(TcpClientSession {
        inner: TcpSession {
            stream,
            read_cipher: None,
            write_cipher: cipher,
            user_psk: cfg.user_psk,
            server_side: false,
            write_header_sent: true,
            write_salt: salt,
            request_salt: salt,
            inbuf: Vec::new(),
            read_buf: Vec::new(),
            read_pos: 0,
            outbuf: Vec::new(),
            out_pos: 0,
            pending_accepted: 0,
            pending_chunk_size: None,
        },
    })
}

/// Server-side session exposing the authenticated user and requested target.
pub struct TcpServerSession<S> {
    inner: TcpSession<S>,
    user_id: String,
    target: SsAddress,
}

impl<S> TcpServerSession<S> {
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn target(&self) -> &SsAddress {
        &self.target
    }

    pub fn into_inner(self) -> S {
        self.inner.stream
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TcpServerSession<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TcpServerSession<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Client-side session.
pub struct TcpClientSession<S> {
    inner: TcpSession<S>,
}

impl<S> TcpClientSession<S> {
    pub fn into_inner(self) -> S {
        self.inner.stream
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TcpClientSession<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TcpClientSession<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

struct TcpSession<S> {
    stream: S,
    read_cipher: Option<TcpCipher>,
    write_cipher: TcpCipher,
    user_psk: [u8; PSK_LEN],
    server_side: bool,
    write_header_sent: bool,
    write_salt: [u8; SALT_LEN],
    request_salt: [u8; SALT_LEN],
    inbuf: Vec<u8>,
    read_buf: Vec<u8>,
    read_pos: usize,
    outbuf: Vec<u8>,
    out_pos: usize,
    pending_accepted: usize,
    /// Chunk plaintext size whose length prefix was already decrypted and whose
    /// payload is still being filled. Keeps a Pending payload fill resumable.
    pending_chunk_size: Option<usize>,
}

fn protocol_error(message: &str) -> io::Error {
    io::Error::other(message.to_string())
}

impl<S: AsyncRead + Unpin> TcpSession<S> {
    /// Buffer at least `need` raw bytes. Returns the available count (may be
    /// smaller only on EOF).
    fn poll_fill(&mut self, cx: &mut Context<'_>, need: usize) -> Poll<io::Result<usize>> {
        let mut chunk = [0u8; 4096];
        while self.inbuf.len() < need {
            let mut read_buf = ReadBuf::new(&mut chunk);
            match Pin::new(&mut self.stream).poll_read(cx, &mut read_buf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {
                    let filled = read_buf.filled().len();
                    if filled == 0 {
                        return Poll::Ready(Ok(self.inbuf.len()));
                    }
                    self.inbuf.extend_from_slice(&chunk[..filled]);
                }
            }
        }
        Poll::Ready(Ok(need))
    }

    fn poll_read_chunk(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        let size = match self.pending_chunk_size {
            Some(size) => size,
            None => {
                let length_len = 2 + TAG_LEN;
                let available = match self.poll_fill(cx, length_len) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => result?,
                };
                if available == 0 {
                    return Poll::Ready(Ok(false));
                }
                if available < length_len {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                let mut length = [0u8; 2 + TAG_LEN];
                length.copy_from_slice(&self.inbuf[..length_len]);
                self.inbuf.drain(..length_len);
                {
                    let cipher = self
                        .read_cipher
                        .as_mut()
                        .ok_or_else(|| protocol_error("missing read cipher"))?;
                    if !cipher.decrypt_packet(&mut length) {
                        return Poll::Ready(Err(protocol_error("ss2022 chunk length tag")));
                    }
                }
                let size = u16::from_be_bytes([length[0], length[1]]) as usize;
                if size > MAX_TCP_CHUNK {
                    return Poll::Ready(Err(protocol_error("ss2022 chunk too large")));
                }
                self.pending_chunk_size = Some(size);
                size
            }
        };

        let data_len = size + TAG_LEN;
        let available = match self.poll_fill(cx, data_len) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result?,
        };
        if available < data_len {
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        }
        let mut data = self.inbuf[..data_len].to_vec();
        self.inbuf.drain(..data_len);
        {
            let cipher = self
                .read_cipher
                .as_mut()
                .ok_or_else(|| protocol_error("missing read cipher"))?;
            if !cipher.decrypt_packet(&mut data) {
                return Poll::Ready(Err(protocol_error("ss2022 chunk data tag")));
            }
        }
        data.truncate(size);
        self.read_buf = data;
        self.read_pos = 0;
        self.pending_chunk_size = None;
        Poll::Ready(Ok(true))
    }

    /// Client-only: read the server response header and its first data chunk.
    fn poll_read_response(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let plain_len = HEADER_PLAIN_LEN + SALT_LEN;
        let header_len = SALT_LEN + plain_len + TAG_LEN;
        let available = match self.poll_fill(cx, header_len) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result?,
        };
        if available == 0 {
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        }
        if available < header_len {
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        }

        let mut salt = [0u8; SALT_LEN];
        salt.copy_from_slice(&self.inbuf[..SALT_LEN]);
        let mut header = self.inbuf[SALT_LEN..header_len].to_vec();
        let mut cipher = TcpCipher::new(METHOD, &self.user_psk, &salt);
        if !cipher.decrypt_packet(&mut header) {
            return Poll::Ready(Err(protocol_error("ss2022 response header tag")));
        }
        if header[0] != SERVER_STREAM_TYPE {
            return Poll::Ready(Err(protocol_error("ss2022 response stream type")));
        }
        let timestamp = u64::from_be_bytes(
            header[1..9]
                .try_into()
                .map_err(|_| protocol_error("ss2022 response timestamp"))?,
        );
        if !random::timestamp_valid(timestamp, random::now_secs()) {
            return Poll::Ready(Err(protocol_error("ss2022 response timestamp window")));
        }
        if header[9..9 + SALT_LEN] != self.request_salt {
            return Poll::Ready(Err(protocol_error("ss2022 response request salt")));
        }
        let data_len = u16::from_be_bytes([header[9 + SALT_LEN], header[10 + SALT_LEN]]) as usize;
        if data_len > MAX_TCP_CHUNK {
            return Poll::Ready(Err(protocol_error("ss2022 response chunk too large")));
        }

        let total = header_len + data_len + TAG_LEN;
        let available = match self.poll_fill(cx, total) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result?,
        };
        if available < total {
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        }
        let mut data = self.inbuf[header_len..total].to_vec();
        self.inbuf.drain(..total);
        if !cipher.decrypt_packet(&mut data) {
            return Poll::Ready(Err(protocol_error("ss2022 response data tag")));
        }
        data.truncate(data_len);
        self.read_buf = data;
        self.read_pos = 0;
        self.read_cipher = Some(cipher);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TcpSession<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_pos < this.read_buf.len() {
                let len = buf.remaining().min(this.read_buf.len() - this.read_pos);
                buf.put_slice(&this.read_buf[this.read_pos..this.read_pos + len]);
                this.read_pos += len;
                return Poll::Ready(Ok(()));
            }
            if this.read_cipher.is_none() {
                match this.poll_read_response(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) => continue,
                }
            }
            match this.poll_read_chunk(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(false)) => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(true)) => continue,
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> TcpSession<S> {
    fn poll_flush_outbuf(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.out_pos < self.outbuf.len() {
            let written = {
                let pending = &self.outbuf[self.out_pos..];
                Pin::new(&mut self.stream).poll_write(cx, pending)
            };
            match written {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(count)) => self.out_pos += count,
            }
        }
        self.outbuf.clear();
        self.out_pos = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_write_chunk(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if !self.outbuf.is_empty() {
            match self.poll_flush_outbuf(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {
                    let accepted = self.pending_accepted;
                    self.pending_accepted = 0;
                    return Poll::Ready(Ok(accepted));
                }
            }
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let accepted = buf.len().min(MAX_TCP_CHUNK);
        let mut data = buf[..accepted].to_vec();
        data.resize(accepted + TAG_LEN, 0);
        let first_server_chunk = self.server_side && !self.write_header_sent;

        self.outbuf.clear();
        self.out_pos = 0;
        if first_server_chunk {
            let mut header = Vec::with_capacity(HEADER_PLAIN_LEN + SALT_LEN + TAG_LEN);
            header.push(SERVER_STREAM_TYPE);
            header.extend_from_slice(&random::now_secs().to_be_bytes());
            header.extend_from_slice(&self.request_salt);
            header.extend_from_slice(&(accepted as u16).to_be_bytes());
            header.resize(HEADER_PLAIN_LEN + SALT_LEN + TAG_LEN, 0);
            self.write_cipher.encrypt_packet(&mut header);
            self.outbuf.extend_from_slice(&self.write_salt);
            self.outbuf.extend_from_slice(&header);
            self.write_header_sent = true;
        } else {
            let mut length = (accepted as u16).to_be_bytes().to_vec();
            length.resize(2 + TAG_LEN, 0);
            self.write_cipher.encrypt_packet(&mut length);
            self.outbuf.extend_from_slice(&length);
        }
        self.write_cipher.encrypt_packet(&mut data);
        self.outbuf.extend_from_slice(&data);
        self.pending_accepted = accepted;
        match self.poll_flush_outbuf(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => {
                self.pending_accepted = 0;
                Poll::Ready(Ok(accepted))
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TcpSession<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_write_chunk(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_flush_outbuf(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_flush_outbuf(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.stream).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use shadowsocks::{
        ServerConfig as RefConfig, context::Context as SsContext, relay::socks5::Address,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;
    use crate::ss2022::{REPLAY_CAPACITY, REPLAY_TTL_SECS, ReplayCache};
    const SERVER_PSK: [u8; PSK_LEN] = [1; PSK_LEN];
    const USER_PSK: [u8; PSK_LEN] = [2; PSK_LEN];
    fn client_config(user_psk: [u8; PSK_LEN]) -> ClientConfig {
        ClientConfig {
            server_psk: SERVER_PSK,
            user_psk,
        }
    }
    fn server_config(users: Vec<super::super::ServerUser>) -> ServerConfig {
        ServerConfig {
            server_psk: SERVER_PSK,
            users,
        }
    }
    fn user(psk: [u8; PSK_LEN]) -> super::super::ServerUser {
        super::super::ServerUser {
            user_id: "user-a".into(),
            psk,
        }
    }
    fn replay() -> ReplayCache {
        ReplayCache::new(REPLAY_CAPACITY, Duration::from_secs(REPLAY_TTL_SECS))
    }
    fn target() -> SsAddress {
        SsAddress::Ip("127.0.0.1:8080".parse().expect("target"))
    }
    #[tokio::test]
    async fn tcp_roundtrip_over_duplex() {
        let (client, server) = duplex(64 * 1024);
        let cfg = server_config(vec![user(USER_PSK)]);
        let task = tokio::spawn(async move {
            let mut session = accept_tcp(server, &cfg, &replay())
                .await
                .unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(session.user_id(), "user-a");
            assert_eq!(session.target(), &target());
            let mut payload = [0u8; 5];
            session.read_exact(&mut payload).await.unwrap();
            session.write_all(&payload).await.unwrap();
            session.flush().await.unwrap();
        });
        let mut session = connect_tcp(client, &client_config(USER_PSK), &target())
            .await
            .unwrap();
        session.write_all(b"hello").await.unwrap();
        session.flush().await.unwrap();
        let mut echoed = [0u8; 5];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");
        task.await.unwrap();
    }
    #[tokio::test]
    async fn chunk_larger_than_16k_roundtrips() {
        let payload = vec![0x5Au8; 20 * 1024];
        let (client, server) = duplex(256 * 1024);
        let cfg = server_config(vec![user(USER_PSK)]);
        let expected = payload.clone();
        let task = tokio::spawn(async move {
            let mut session = accept_tcp(server, &cfg, &replay())
                .await
                .unwrap_or_else(|error| panic!("{error:?}"));
            let mut received = vec![0u8; expected.len()];
            session.read_exact(&mut received).await.unwrap();
            assert_eq!(received, expected);
            session.write_all(&received).await.unwrap();
            session.flush().await.unwrap();
        });
        let mut session = connect_tcp(client, &client_config(USER_PSK), &target())
            .await
            .unwrap();
        session.write_all(&payload).await.unwrap();
        session.flush().await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        task.await.unwrap();
    }
    #[tokio::test]
    async fn wire_chunk_larger_than_16k_is_accepted() {
        let payload = vec![0xA5u8; 20 * 1024];
        let bytes = captured_handshake_with(
            &client_config(USER_PSK),
            &[0x01, 1, 2, 3, 4, 0, 80],
            None,
            &payload,
        )
        .await;
        let (mut writer, server) = duplex(128 * 1024);
        writer.write_all(&bytes).await.unwrap();
        drop(writer);
        let cfg = server_config(vec![user(USER_PSK)]);
        let mut session = accept_tcp(server, &cfg, &replay())
            .await
            .unwrap_or_else(|error| panic!("{error:?}"));
        let mut received = vec![0u8; payload.len()];
        session.read_exact(&mut received).await.unwrap();
        assert_eq!(received, payload);
    }
    #[tokio::test]
    async fn fragmented_arrival_resumes_a_partial_chunk() {
        let payload = vec![0x7Eu8; 8 * 1024];
        let mut client = connect_tcp(Capture::default(), &client_config(USER_PSK), &target())
            .await
            .unwrap();
        client.write_all(&payload).await.unwrap();
        client.flush().await.unwrap();
        let bytes = client.into_inner().bytes;

        let cfg = server_config(vec![user(USER_PSK)]);
        let stream = Fragmenter {
            bytes,
            pos: 0,
            piece: 3,
            yield_next: false,
        };
        let mut server = accept_tcp(stream, &cfg, &replay())
            .await
            .unwrap_or_else(|error| panic!("{error:?}"));
        let mut received = vec![0u8; payload.len()];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received, payload);
    }
    #[tokio::test]
    async fn reference_client_interop() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = server_config(vec![user(USER_PSK)]);
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut session = accept_tcp(stream, &cfg, &replay())
                .await
                .unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(session.user_id(), "user-a");
            let mut payload = [0u8; 5];
            session.read_exact(&mut payload).await.unwrap();
            session.write_all(&payload).await.unwrap();
            session.flush().await.unwrap();
        });

        use base64::Engine as _;
        let engine = base64::engine::general_purpose::STANDARD;
        let password = format!("{}:{}", engine.encode(SERVER_PSK), engine.encode(USER_PSK));
        let reference =
            RefConfig::new(addr, password, CipherKind::AEAD2022_BLAKE3_AES_128_GCM).unwrap();
        let context = SsContext::new_shared(shadowsocks::config::ServerType::Local);
        let mut client = shadowsocks::ProxyClientStream::connect(
            context,
            &reference,
            Address::SocketAddress("127.0.0.1:9".parse().unwrap()),
        )
        .await
        .unwrap();
        client.write_all(b"hello").await.unwrap();
        client.flush().await.unwrap();
        let mut echoed = [0u8; 5];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");
        task.await.unwrap();
    }

    #[tokio::test]
    async fn eih_rejects_unknown_user_and_wrong_server_psk() {
        for cfg in [
            server_config(vec![user([9; PSK_LEN])]),
            server_config(Vec::new()),
        ] {
            let bytes = captured_handshake(&client_config(USER_PSK)).await;
            let error = accept_bytes(bytes, cfg).await.unwrap_err();
            assert!(matches!(error, Ss2022Error::UnknownUser), "{error:?}");
        }
        let mut wrong = client_config(USER_PSK);
        wrong.server_psk = [7; PSK_LEN];
        let error = accept_bytes(
            captured_handshake(&wrong).await,
            server_config(vec![user(USER_PSK)]),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Ss2022Error::UnknownUser), "{error:?}");
    }

    #[tokio::test]
    async fn stale_timestamp_is_rejected() {
        let (client, server) = duplex(64 * 1024);
        let cfg = server_config(vec![user(USER_PSK)]);
        let stale = random::now_secs().saturating_sub(120);
        connect_tcp_at(client, &client_config(USER_PSK), &target(), stale)
            .await
            .unwrap_or_else(|error| panic!("{error:?}"));
        let error = match accept_tcp(server, &cfg, &replay()).await {
            Ok(_) => panic!("expected stale timestamp rejection"),
            Err(error) => error,
        };
        assert!(matches!(error, Ss2022Error::InvalidTimestamp), "{error:?}");
    }

    #[tokio::test]
    async fn replayed_handshake_is_rejected() {
        let bytes = captured_handshake(&client_config(USER_PSK)).await;
        let cache = replay();
        let cfg = server_config(vec![user(USER_PSK)]);
        accept_bytes_with(bytes.clone(), &cfg, &cache)
            .await
            .unwrap();
        let error = accept_bytes_with(bytes, &cfg, &cache).await.unwrap_err();
        assert!(matches!(error, Ss2022Error::ReplayDetected), "{error:?}");
        assert_eq!(cache.duplicates(), 1);
    }

    async fn captured_handshake(cfg: &ClientConfig) -> Vec<u8> {
        let capture = Capture::default();
        let session = connect_tcp(capture, cfg, &target()).await.unwrap();
        session.into_inner().bytes
    }

    async fn accept_bytes(bytes: Vec<u8>, cfg: ServerConfig) -> Result<(), Ss2022Error> {
        accept_bytes_with(bytes, &cfg, &replay()).await
    }

    async fn accept_bytes_with(
        bytes: Vec<u8>,
        cfg: &ServerConfig,
        cache: &ReplayCache,
    ) -> Result<(), Ss2022Error> {
        let (mut writer, server) = duplex(64 * 1024);
        writer.write_all(&bytes).await.unwrap();
        drop(writer);
        accept_tcp(server, cfg, cache).await.map(|_| ())
    }

    #[tokio::test]
    async fn malformed_inputs_fail_closed() {
        let cfg = server_config(vec![user(USER_PSK)]);
        let good = captured_handshake(&client_config(USER_PSK)).await;
        let mut truncated_tag = good.clone();
        truncated_tag.pop();
        let cases: Vec<Vec<u8>> = vec![
            vec![0u8; 4],
            captured_handshake_with(&client_config(USER_PSK), &[0x09, 0, 0], None, &[]).await,
            captured_handshake_with(
                &client_config(USER_PSK),
                &[0x01, 1, 2, 3, 4, 0, 80],
                Some(usize::from(u16::MAX)),
                &[],
            )
            .await,
            truncated_tag,
        ];
        for bytes in cases {
            assert!(accept_bytes(bytes, cfg.clone()).await.is_err());
        }
    }

    async fn captured_handshake_with(
        cfg: &ClientConfig,
        address: &[u8],
        declared_len: Option<usize>,
        payload: &[u8],
    ) -> Vec<u8> {
        let salt = random::random_salt().unwrap();
        let mut cipher = TcpCipher::new(METHOD, &cfg.user_psk, &salt);
        let eih = eih::encrypt_tcp(&cfg.server_psk, &salt, &cfg.user_psk).unwrap();
        let padding = random::padding_size(0).unwrap();
        let data_len = address.len() + 2 + padding;
        let declared = declared_len.unwrap_or(data_len);
        let mut header = vec![CLIENT_STREAM_TYPE];
        header.extend_from_slice(&random::now_secs().to_be_bytes());
        header.extend_from_slice(&(declared as u16).to_be_bytes());
        header.resize(HEADER_PLAIN_LEN + TAG_LEN, 0);
        cipher.encrypt_packet(&mut header);
        let mut data = address.to_vec();
        data.extend_from_slice(&(padding as u16).to_be_bytes());
        data.resize(data_len, 0);
        data.resize(data_len + TAG_LEN, 0);
        cipher.encrypt_packet(&mut data);
        let mut bytes = salt.to_vec();
        bytes.extend_from_slice(&eih);
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&data);
        if !payload.is_empty() {
            let mut length = (payload.len() as u16).to_be_bytes().to_vec();
            length.resize(2 + TAG_LEN, 0);
            cipher.encrypt_packet(&mut length);
            let mut chunk = payload.to_vec();
            chunk.resize(payload.len() + TAG_LEN, 0);
            cipher.encrypt_packet(&mut chunk);
            bytes.extend_from_slice(&length);
            bytes.extend_from_slice(&chunk);
        }
        bytes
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

    /// Delivers at most `piece` bytes per poll and yields before the next piece,
    /// so every fill that spans pieces must resume without re-reading a length.
    struct Fragmenter {
        bytes: Vec<u8>,
        pos: usize,
        piece: usize,
        yield_next: bool,
    }

    impl AsyncRead for Fragmenter {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if this.pos >= this.bytes.len() || buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if this.yield_next {
                this.yield_next = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let end = (this.pos + this.piece.min(buf.remaining())).min(this.bytes.len());
            buf.put_slice(&this.bytes[this.pos..end]);
            this.pos = end;
            this.yield_next = this.pos < this.bytes.len();
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Fragmenter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}
