//! Shadowsocks 2022 (`2022-blake3-aes-128-gcm`) protocol primitives.
//!
//! The AEAD-2022 ciphers come from `shadowsocks-crypto`; the Extensible Identity
//! Header (EIH), address headers, TCP framing and UDP packet layouts are implemented
//! here so the authenticated user identity stays observable to the caller.
//! Protocol shapes follow the reference implementation in `shadowsocks-1.24.0`
//! (`relay/tcprelay/aead_2022.rs`, `relay/udprelay/aead_2022.rs`) and sip022.

mod address;
mod codec;
mod eih;
mod random;
mod replay;
mod tcp;
mod udp;
mod users;

pub use address::SsAddress;
pub use random::random_u64;
pub use replay::ReplayCache;
pub use tcp::{TcpClientSession, TcpServerSession, accept_tcp, accept_tcp_with_index, connect_tcp};
pub use udp::{
    UdpRequest, UdpResponseControl, decode_udp_request, decode_udp_request_with_index,
    decode_udp_response, decode_udp_response_with_control, encode_udp_request, encode_udp_response,
};
pub use users::UserIndex;

use thiserror::Error;

/// The only Shadowsocks 2022 method served by the native data plane.
pub const METHOD_2022_BLAKE3_AES_128_GCM: &str = "2022-blake3-aes-128-gcm";
/// Pre-shared key length for `2022-blake3-aes-128-gcm`.
pub const PSK_LEN: usize = 16;
/// AEAD tag length for `2022-blake3-aes-128-gcm`.
pub(crate) const TAG_LEN: usize = 16;
/// Salt (session nonce) length for `2022-blake3-aes-128-gcm`.
pub(crate) const SALT_LEN: usize = 16;
/// EIH length.
pub(crate) const EIH_LEN: usize = 16;
/// Absolute timestamp tolerance for TCP and UDP streams, in seconds.
pub const SERVER_STREAM_TIMESTAMP_MAX_DIFF: u64 = 30;
/// Maximum random padding size.
pub(crate) const MAX_PADDING_SIZE: usize = 900;
/// Maximum plaintext size of one TCP chunk, matching the sip022 `u16` length field.
/// Bounds per-chunk buffers on both directions.
pub const MAX_TCP_CHUNK: usize = u16::MAX as usize;
/// Replay window: twice the timestamp tolerance.
pub const REPLAY_TTL_SECS: u64 = 2 * SERVER_STREAM_TIMESTAMP_MAX_DIFF;
/// Default bounded replay cache capacity.
pub const REPLAY_CAPACITY: usize = 8192;

/// One authorized user of an SS2022 listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerUser {
    pub user_id: String,
    pub psk: [u8; PSK_LEN],
}

/// Server-side listener credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub server_psk: [u8; PSK_LEN],
    pub users: Vec<ServerUser>,
}

/// Client-side credentials for one listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub server_psk: [u8; PSK_LEN],
    pub user_psk: [u8; PSK_LEN],
}

/// Decode a base64.StdEncoding 16-byte pre-shared key.
pub fn decode_psk_b64(value: &str) -> Result<[u8; PSK_LEN], String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| "PSK must be base64 std encoding".to_string())?;
    bytes
        .try_into()
        .map_err(|_| format!("PSK must decode to {PSK_LEN} bytes"))
}

/// Protocol decoder failure. Handshake paths never panic and never echo bytes.
#[derive(Debug, Error)]
pub enum Ss2022Error {
    #[error("packet is too short")]
    PacketTooShort,
    #[error("invalid address header")]
    InvalidAddress,
    #[error("invalid padding")]
    InvalidPadding,
    #[error("EIH is missing")]
    MissingEih,
    #[error("unknown user identity")]
    UnknownUser,
    #[error("invalid method")]
    InvalidMethod,
    #[error("header authentication failed")]
    DecryptHeader,
    #[error("data authentication failed")]
    DecryptData,
    #[error("invalid stream type")]
    InvalidStreamType,
    #[error("timestamp is outside the allowed window")]
    InvalidTimestamp,
    #[error("replayed salt or packet identity")]
    ReplayDetected,
    #[error("chunk exceeds the size bound")]
    ChunkTooLarge,
    #[error("request salt does not match the client salt")]
    RequestSaltMismatch,
    #[error("unexpected end of stream")]
    UnexpectedEof,
    #[error("random source failed")]
    Random,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
