//! Unified 12-byte binary frame codec and inner IPv4/IPv6 checks for Virtual LANs.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use bytes::Bytes;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::vlan_auth::{VLAN_KEY_LEN, VLAN_NONCE_LEN, VLAN_SIGNATURE_LEN};

pub const VLAN_WIRE_VERSION: u8 = 1;
pub const VLAN_VERSION_FLAGS_V1: u8 = 0x10;
pub const VLAN_FRAME_HEADER_LEN: usize = 12;
pub const VLAN_HANDSHAKE_MAX_FRAME_LEN: usize = 1024;
pub const VLAN_DEFAULT_PAYLOAD_MTU: u16 = 1380;
pub const VLAN_MIN_PAYLOAD_MTU: u16 = 1280;
pub const VLAN_MAX_PAYLOAD_MTU: u16 = 1400;
pub const VLAN_KEEPALIVE_SECS: u16 = 25;
pub const VLAN_IDLE_TIMEOUT_SECS: u64 = 75;

pub const FRAME_L3_PACKET: u8 = 0x01;
pub const FRAME_PING: u8 = 0x02;
pub const FRAME_PONG: u8 = 0x03;
pub const FRAME_ERROR_CLOSE: u8 = 0x04;
pub const FRAME_CLIENT_HELLO: u8 = 0x10;
pub const FRAME_SERVER_CHALLENGE: u8 = 0x11;
pub const FRAME_CLIENT_AUTH: u8 = 0x12;
pub const FRAME_SERVER_READY: u8 = 0x13;

pub const ERROR_PEER_REVOKED: &str = "peer_revoked";
pub const ERROR_VLAN_REMOVED: &str = "vlan_removed";
pub const ERROR_MEMBERSHIP_BANNED: &str = "membership_banned";
pub const ERROR_PROTOCOL_ERROR: &str = "protocol_error";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum VlanWireError {
    #[error("I/O error: {0}")]
    Io(String),
    #[error("frame truncated")]
    Truncated,
    #[error("unsupported wire version flags: 0x{0:02x}")]
    UnsupportedVersion(u8),
    #[error("unknown frame type: 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("frame payload length {len} exceeds limit {limit} for type 0x{frame_type:02x}")]
    FrameTooLarge {
        frame_type: u8,
        len: usize,
        limit: usize,
    },
    #[error("invalid payload for frame type 0x{frame_type:02x}: {reason}")]
    InvalidPayload {
        frame_type: u8,
        reason: &'static str,
    },
    #[error("invalid vlan_id: {0}")]
    InvalidVlanId(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum IpPacketError {
    #[error("IP packet too short")]
    TooShort,
    #[error("unsupported IP version {0}")]
    UnsupportedVersion(u8),
    #[error("invalid IPv4 header length {0}")]
    InvalidIpv4Ihl(usize),
    #[error("IP packet length mismatch: expected {expected}, actual {actual}")]
    LengthMismatch { expected: usize, actual: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpPacketSummary {
    pub src: IpAddr,
    pub dst: IpAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlanFrameHeader {
    pub frame_len: u16,
    pub version_flags: u8,
    pub frame_type: u8,
    pub src_peer_slot: u32,
    pub dst_peer_slot: u32,
}

impl VlanFrameHeader {
    pub fn encode(&self) -> [u8; VLAN_FRAME_HEADER_LEN] {
        let mut buf = [0u8; VLAN_FRAME_HEADER_LEN];
        buf[0..2].copy_from_slice(&self.frame_len.to_be_bytes());
        buf[2] = self.version_flags;
        buf[3] = self.frame_type;
        buf[4..8].copy_from_slice(&self.src_peer_slot.to_be_bytes());
        buf[8..12].copy_from_slice(&self.dst_peer_slot.to_be_bytes());
        buf
    }

    pub fn decode(bytes: &[u8; VLAN_FRAME_HEADER_LEN]) -> Self {
        Self {
            frame_len: u16::from_be_bytes([bytes[0], bytes[1]]),
            version_flags: bytes[2],
            frame_type: bytes[3],
            src_peer_slot: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            dst_peer_slot: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanFrame {
    pub frame_type: u8,
    pub src_peer_slot: u32,
    pub dst_peer_slot: u32,
    pub payload: Bytes,
}

/// Validates ASCII `[a-z0-9][a-z0-9_-]{0,63}` Virtual LAN identifier.
pub fn validate_vlan_id(vlan_id: &str) -> Result<(), String> {
    let bytes = vlan_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err("vlan_id must be 1..=64 ASCII characters".to_string());
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err("vlan_id must start with [a-z0-9]".to_string());
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("vlan_id may only contain [a-z0-9_-]".to_string());
    }
    Ok(())
}

fn validate_frame_len(
    frame_type: u8,
    len: usize,
    max_l3_payload_len: usize,
) -> Result<(), VlanWireError> {
    match frame_type {
        FRAME_L3_PACKET => {
            let limit = max_l3_payload_len.min(VLAN_MAX_PAYLOAD_MTU as usize);
            if len > limit {
                return Err(VlanWireError::FrameTooLarge {
                    frame_type,
                    len,
                    limit,
                });
            }
        }
        FRAME_PING | FRAME_PONG => {
            if len != 8 {
                return Err(VlanWireError::InvalidPayload {
                    frame_type,
                    reason: "ping/pong payload must be 8 bytes",
                });
            }
        }
        FRAME_ERROR_CLOSE
        | FRAME_CLIENT_HELLO
        | FRAME_SERVER_CHALLENGE
        | FRAME_CLIENT_AUTH
        | FRAME_SERVER_READY => {
            if len > VLAN_HANDSHAKE_MAX_FRAME_LEN {
                return Err(VlanWireError::FrameTooLarge {
                    frame_type,
                    len,
                    limit: VLAN_HANDSHAKE_MAX_FRAME_LEN,
                });
            }
        }
        _ => return Err(VlanWireError::UnknownFrameType(frame_type)),
    }
    Ok(())
}

/// Reads one framed message, returning `Ok(None)` on clean EOF before the header.
pub async fn read_vlan_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_l3_payload_len: usize,
) -> Result<Option<VlanFrame>, VlanWireError> {
    let mut header_bytes = [0u8; VLAN_FRAME_HEADER_LEN];
    let first = reader
        .read(&mut header_bytes[..1])
        .await
        .map_err(|error| VlanWireError::Io(error.to_string()))?;
    if first == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut header_bytes[1..])
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                VlanWireError::Truncated
            } else {
                VlanWireError::Io(error.to_string())
            }
        })?;
    let header = VlanFrameHeader::decode(&header_bytes);
    if (header.version_flags >> 4) != VLAN_WIRE_VERSION {
        return Err(VlanWireError::UnsupportedVersion(header.version_flags));
    }
    let len = header.frame_len as usize;
    validate_frame_len(header.frame_type, len, max_l3_payload_len)?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                VlanWireError::Truncated
            } else {
                VlanWireError::Io(error.to_string())
            }
        })?;
    }
    Ok(Some(VlanFrame {
        frame_type: header.frame_type,
        src_peer_slot: header.src_peer_slot,
        dst_peer_slot: header.dst_peer_slot,
        payload: Bytes::from(payload),
    }))
}

pub fn encode_vlan_frame(
    frame_type: u8,
    src_peer_slot: u32,
    dst_peer_slot: u32,
    payload: &[u8],
) -> Result<Vec<u8>, VlanWireError> {
    validate_frame_len(frame_type, payload.len(), VLAN_MAX_PAYLOAD_MTU as usize)?;
    let frame_len = u16::try_from(payload.len()).map_err(|_| VlanWireError::FrameTooLarge {
        frame_type,
        len: payload.len(),
        limit: u16::MAX as usize,
    })?;
    let header = VlanFrameHeader {
        frame_len,
        version_flags: VLAN_VERSION_FLAGS_V1,
        frame_type,
        src_peer_slot,
        dst_peer_slot,
    };
    let mut out = Vec::with_capacity(VLAN_FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(payload);
    Ok(out)
}

pub async fn write_vlan_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame_type: u8,
    src_peer_slot: u32,
    dst_peer_slot: u32,
    payload: &[u8],
) -> Result<(), VlanWireError> {
    let encoded = encode_vlan_frame(frame_type, src_peer_slot, dst_peer_slot, payload)?;
    writer
        .write_all(&encoded)
        .await
        .map_err(|error| VlanWireError::Io(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| VlanWireError::Io(error.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHello {
    pub vlan_id: String,
    pub peer_public_key: [u8; VLAN_KEY_LEN],
    pub client_nonce: [u8; VLAN_NONCE_LEN],
}

impl ClientHello {
    pub fn encode(&self) -> Result<Vec<u8>, VlanWireError> {
        validate_vlan_id(&self.vlan_id).map_err(VlanWireError::InvalidVlanId)?;
        let mut out = Vec::with_capacity(3 + self.vlan_id.len() + VLAN_KEY_LEN + VLAN_NONCE_LEN);
        out.push(VLAN_WIRE_VERSION);
        out.extend_from_slice(&(self.vlan_id.len() as u16).to_be_bytes());
        out.extend_from_slice(self.vlan_id.as_bytes());
        out.extend_from_slice(&self.peer_public_key);
        out.extend_from_slice(&self.client_nonce);
        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, VlanWireError> {
        let invalid = |reason| VlanWireError::InvalidPayload {
            frame_type: FRAME_CLIENT_HELLO,
            reason,
        };
        if payload.len() < 3 + VLAN_KEY_LEN + VLAN_NONCE_LEN {
            return Err(invalid("CLIENT_HELLO too short"));
        }
        if payload[0] != VLAN_WIRE_VERSION {
            return Err(invalid("unsupported CLIENT_HELLO proto_ver"));
        }
        let vlan_len = u16::from_be_bytes([payload[1], payload[2]]) as usize;
        let expected = 3 + vlan_len + VLAN_KEY_LEN + VLAN_NONCE_LEN;
        if payload.len() != expected {
            return Err(invalid("CLIENT_HELLO length mismatch"));
        }
        let vlan_end = 3 + vlan_len;
        let vlan_id = std::str::from_utf8(&payload[3..vlan_end])
            .map_err(|_| invalid("CLIENT_HELLO vlan_id is not UTF-8"))?
            .to_string();
        validate_vlan_id(&vlan_id).map_err(VlanWireError::InvalidVlanId)?;
        let mut peer_public_key = [0u8; VLAN_KEY_LEN];
        peer_public_key.copy_from_slice(&payload[vlan_end..vlan_end + VLAN_KEY_LEN]);
        let mut client_nonce = [0u8; VLAN_NONCE_LEN];
        client_nonce.copy_from_slice(&payload[vlan_end + VLAN_KEY_LEN..expected]);
        Ok(Self {
            vlan_id,
            peer_public_key,
            client_nonce,
        })
    }
}

pub fn decode_server_challenge(payload: &[u8]) -> Result<[u8; VLAN_NONCE_LEN], VlanWireError> {
    payload
        .try_into()
        .map_err(|_| VlanWireError::InvalidPayload {
            frame_type: FRAME_SERVER_CHALLENGE,
            reason: "SERVER_CHALLENGE must be 32 bytes",
        })
}

pub fn decode_client_auth(payload: &[u8]) -> Result<[u8; VLAN_SIGNATURE_LEN], VlanWireError> {
    payload
        .try_into()
        .map_err(|_| VlanWireError::InvalidPayload {
            frame_type: FRAME_CLIENT_AUTH,
            reason: "CLIENT_AUTH must be 64 bytes",
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerReady {
    pub assigned_peer_slot_id: u32,
    pub payload_mtu: u16,
    pub keepalive_secs: u16,
}

impl ServerReady {
    pub fn encode(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..4].copy_from_slice(&self.assigned_peer_slot_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.payload_mtu.to_be_bytes());
        out[6..8].copy_from_slice(&self.keepalive_secs.to_be_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, VlanWireError> {
        if payload.len() != 8 {
            return Err(VlanWireError::InvalidPayload {
                frame_type: FRAME_SERVER_READY,
                reason: "SERVER_READY must be 8 bytes",
            });
        }
        Ok(Self {
            assigned_peer_slot_id: u32::from_be_bytes([
                payload[0], payload[1], payload[2], payload[3],
            ]),
            payload_mtu: u16::from_be_bytes([payload[4], payload[5]]),
            keepalive_secs: u16::from_be_bytes([payload[6], payload[7]]),
        })
    }
}

pub fn encode_error_close(reason: &str) -> Result<Vec<u8>, VlanWireError> {
    if reason.len() + 2 > VLAN_HANDSHAKE_MAX_FRAME_LEN {
        return Err(VlanWireError::FrameTooLarge {
            frame_type: FRAME_ERROR_CLOSE,
            len: reason.len() + 2,
            limit: VLAN_HANDSHAKE_MAX_FRAME_LEN,
        });
    }
    let mut out = Vec::with_capacity(2 + reason.len());
    out.extend_from_slice(&(reason.len() as u16).to_be_bytes());
    out.extend_from_slice(reason.as_bytes());
    Ok(out)
}

pub fn decode_error_close(payload: &[u8]) -> Result<String, VlanWireError> {
    let invalid = |reason| VlanWireError::InvalidPayload {
        frame_type: FRAME_ERROR_CLOSE,
        reason,
    };
    if payload.len() < 2 {
        return Err(invalid("ERROR_CLOSE too short"));
    }
    let len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() != 2 + len {
        return Err(invalid("ERROR_CLOSE length mismatch"));
    }
    std::str::from_utf8(&payload[2..])
        .map(ToOwned::to_owned)
        .map_err(|_| invalid("ERROR_CLOSE reason is not UTF-8"))
}

pub fn encode_ping_pong(token: u64) -> [u8; 8] {
    token.to_be_bytes()
}

pub fn decode_ping_pong(payload: &[u8]) -> Result<u64, VlanWireError> {
    let bytes: [u8; 8] = payload
        .try_into()
        .map_err(|_| VlanWireError::InvalidPayload {
            frame_type: FRAME_PING,
            reason: "ping/pong payload must be 8 bytes",
        })?;
    Ok(u64::from_be_bytes(bytes))
}

/// Validates inner IPv4/IPv6 header bounds and exact payload length matching.
pub fn inspect_ip_packet(packet: &[u8]) -> Result<IpPacketSummary, IpPacketError> {
    let first = *packet.first().ok_or(IpPacketError::TooShort)?;
    match first >> 4 {
        4 => {
            if packet.len() < 20 {
                return Err(IpPacketError::TooShort);
            }
            let ihl = usize::from(packet[0] & 0x0f) * 4;
            if ihl < 20 || ihl > packet.len() {
                return Err(IpPacketError::InvalidIpv4Ihl(ihl));
            }
            let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
            if total_len != packet.len() {
                return Err(IpPacketError::LengthMismatch {
                    expected: total_len,
                    actual: packet.len(),
                });
            }
            let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
            let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
            Ok(IpPacketSummary {
                src: IpAddr::V4(src),
                dst: IpAddr::V4(dst),
            })
        }
        6 => {
            if packet.len() < 40 {
                return Err(IpPacketError::TooShort);
            }
            let payload_len = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
            let expected = 40 + payload_len;
            if expected != packet.len() {
                return Err(IpPacketError::LengthMismatch {
                    expected,
                    actual: packet.len(),
                });
            }
            let mut src = [0u8; 16];
            let mut dst = [0u8; 16];
            src.copy_from_slice(&packet[8..24]);
            dst.copy_from_slice(&packet[24..40]);
            Ok(IpPacketSummary {
                src: IpAddr::V6(Ipv6Addr::from(src)),
                dst: IpAddr::V6(Ipv6Addr::from(dst)),
            })
        }
        version => Err(IpPacketError::UnsupportedVersion(version)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trip_and_limits() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let payload = vec![0xab; 1380];
        write_vlan_frame(&mut client, FRAME_L3_PACKET, 7, 9, &payload)
            .await
            .expect("write");
        let frame = read_vlan_frame(&mut server, 1380)
            .await
            .expect("read")
            .expect("some");
        assert_eq!(frame.frame_type, FRAME_L3_PACKET);
        assert_eq!(frame.src_peer_slot, 7);
        assert_eq!(frame.dst_peer_slot, 9);
        assert_eq!(frame.payload.len(), 1380);
        drop(client);
        assert!(read_vlan_frame(&mut server, 1380).await.unwrap().is_none());

        let (mut bad_client, mut bad_server) = tokio::io::duplex(4096);
        let mut header = VlanFrameHeader {
            frame_len: 1381,
            version_flags: VLAN_VERSION_FLAGS_V1,
            frame_type: FRAME_L3_PACKET,
            src_peer_slot: 0,
            dst_peer_slot: 0,
        }
        .encode();
        bad_client.write_all(&header).await.unwrap();
        assert!(matches!(
            read_vlan_frame(&mut bad_server, 1380).await,
            Err(VlanWireError::FrameTooLarge { .. })
        ));

        let (mut ver_client, mut ver_server) = tokio::io::duplex(64);
        header[2] = 0x20;
        ver_client.write_all(&header).await.unwrap();
        assert!(matches!(
            read_vlan_frame(&mut ver_server, 1380).await,
            Err(VlanWireError::UnsupportedVersion(0x20))
        ));
    }

    #[test]
    fn handshake_and_control_payload_round_trip() {
        let hello = ClientHello {
            vlan_id: "home_1-lan".into(),
            peer_public_key: [3u8; 32],
            client_nonce: [4u8; 32],
        };
        assert_eq!(
            ClientHello::decode(&hello.encode().unwrap()).unwrap(),
            hello
        );

        let ready = ServerReady {
            assigned_peer_slot_id: 42,
            payload_mtu: 1380,
            keepalive_secs: 25,
        };
        assert_eq!(ServerReady::decode(&ready.encode()).unwrap(), ready);

        let err = encode_error_close(ERROR_MEMBERSHIP_BANNED).unwrap();
        assert_eq!(decode_error_close(&err).unwrap(), ERROR_MEMBERSHIP_BANNED);
        assert_eq!(decode_ping_pong(&encode_ping_pong(99)).unwrap(), 99);
    }

    #[test]
    fn inspect_ip_packet_validates_v4_and_v6_lengths() {
        let mut v4 = vec![0u8; 28];
        v4[0] = 0x45;
        v4[2..4].copy_from_slice(&28u16.to_be_bytes());
        v4[12..16].copy_from_slice(&[100, 64, 1, 2]);
        v4[16..20].copy_from_slice(&[100, 64, 1, 3]);
        let summary = inspect_ip_packet(&v4).unwrap();
        assert_eq!(summary.src, "100.64.1.2".parse::<IpAddr>().unwrap());
        assert_eq!(summary.dst, "100.64.1.3".parse::<IpAddr>().unwrap());

        v4[2..4].copy_from_slice(&27u16.to_be_bytes());
        assert!(matches!(
            inspect_ip_packet(&v4),
            Err(IpPacketError::LengthMismatch { .. })
        ));

        let mut v6 = vec![0u8; 1380];
        v6[0] = 0x60;
        v6[4..6].copy_from_slice(&1340u16.to_be_bytes());
        let src: Ipv6Addr = "fd00:10::1".parse().unwrap();
        let dst: Ipv6Addr = "fd00:10::2".parse().unwrap();
        v6[8..24].copy_from_slice(&src.octets());
        v6[24..40].copy_from_slice(&dst.octets());
        let summary = inspect_ip_packet(&v6).unwrap();
        assert_eq!(summary.src, IpAddr::V6(src));
        assert_eq!(summary.dst, IpAddr::V6(dst));

        v6[4..6].copy_from_slice(&1339u16.to_be_bytes());
        assert!(matches!(
            inspect_ip_packet(&v6),
            Err(IpPacketError::LengthMismatch { .. })
        ));
    }
}
