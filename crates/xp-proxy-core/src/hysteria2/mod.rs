//! Hysteria2 protocol primitives.
//!
//! The wire shapes follow `HyNetworks/hysteria` `app/v2.14.0`
//! (`core/internal/protocol/proxy.go` and `http.go`). QUIC/H3 transport lives in the
//! listener and outbound modules; this module owns the reusable framing so both
//! directions and the L1 tests share one implementation.

mod auth;
mod client;
mod frame;
mod obfs;
pub mod snapshot;
mod udp;
mod varint;

pub use auth::{CcRx, UserPass, parse_userpass};
pub use client::{Client, ClientConfig, ClientError, Hysteria2TcpStream};
pub use frame::{
    TcpRequest, TcpResponse, TcpStatus, encode_vlan_stream_header, read_tcp_request,
    read_tcp_response, read_vlan_stream_header, write_tcp_response,
};
pub use obfs::{ObfsUdpSocket, Salamander};
pub use udp::{ReassembledUdp, Reassembler, UdpPacket};
pub use varint::{
    MAX as MAX_VARINT, decode as decode_varint, encode as encode_varint, encoded_len,
};

use thiserror::Error;

/// First frame of a Hysteria2 TCP relay stream.
pub const FRAME_TYPE_TCP_REQUEST: u64 = 0x401;
/// First frame of a Hysteria2 Virtual LAN bidirectional stream.
pub const FRAME_TYPE_XP_VLAN: u64 = 0x402;
/// Maximum target address length in a TCP request or UDP datagram.
pub const MAX_ADDRESS_LENGTH: usize = 2048;
/// Maximum TCP error message length.
pub const MAX_MESSAGE_LENGTH: usize = 2048;
/// Maximum random padding in a TCP frame.
pub const MAX_PADDING_LENGTH: usize = 4096;
/// Maximum size of one QUIC datagram frame carrying UDP relay traffic.
pub const MAX_DATAGRAM_FRAME_SIZE: usize = 1200;
/// Maximum reassembled UDP payload.
pub const MAX_UDP_PAYLOAD: usize = 4096;
/// Default Hysteria2 server port.
pub const DEFAULT_PORT: u16 = 443;
/// Auth request authority.
pub const AUTH_AUTHORITY: &str = "hysteria";
/// Auth request path.
pub const AUTH_PATH: &str = "/auth";
/// Auth request header.
pub const HEADER_AUTH: &str = "hysteria-auth";
/// Congestion-control receive-rate header.
pub const HEADER_CC_RX: &str = "hysteria-cc-rx";
/// Random padding header.
pub const HEADER_PADDING: &str = "hysteria-padding";
/// Whether the server relays UDP.
pub const HEADER_UDP_ENABLED: &str = "hysteria-udp";
/// Successful auth status.
pub const AUTH_OK_STATUS: u16 = 233;

/// Protocol decoder or encoder failure. Unauthenticated paths never echo bytes.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Hysteria2Error {
    #[error("packet is too short")]
    PacketTooShort,
    #[error("varint exceeds the QUIC range")]
    VarIntOverflow,
    #[error("unexpected frame type")]
    InvalidFrameType,
    #[error("target address is empty")]
    AddressEmpty,
    #[error("target address exceeds the size bound")]
    AddressTooLong,
    #[error("target address is not UTF-8")]
    InvalidAddress,
    #[error("padding exceeds the size bound")]
    PaddingTooLong,
    #[error("message exceeds the size bound")]
    MessageTooLong,
    #[error("invalid TCP response status")]
    InvalidStatus,
    #[error("response message is not UTF-8")]
    InvalidMessage,
    #[error("invalid UDP fragment identity")]
    InvalidFragment,
    #[error("UDP payload exceeds the size bound")]
    PayloadTooLarge,
    #[error("datagram exceeds the frame size bound")]
    DatagramTooLarge,
    #[error("authentication string is invalid")]
    InvalidAuth,
    #[error("random source failed")]
    Random,
}
