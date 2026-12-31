//! Hysteria2 TCP relay framing.
//!
//! ```text
//! request  = 0x401 | addr_len | "host:port" | padding_len | padding
//! response = status | msg_len | message | padding_len | padding
//! ```
//!
//! `status` is `0` for success and `1` for failure.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{
    FRAME_TYPE_TCP_REQUEST, FRAME_TYPE_XP_VLAN, Hysteria2Error, MAX_ADDRESS_LENGTH,
    MAX_MESSAGE_LENGTH, MAX_PADDING_LENGTH, varint,
};

/// TCP relay response status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpStatus {
    Ok,
    Error,
}

impl TcpStatus {
    fn as_byte(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
        }
    }

    fn from_byte(value: u8) -> Result<Self, Hysteria2Error> {
        match value {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Error),
            _ => Err(Hysteria2Error::InvalidStatus),
        }
    }
}

/// Decoded TCP relay request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpRequest {
    pub address: String,
    pub padding: Vec<u8>,
}

impl TcpRequest {
    /// Serializes the request prefix. The caller writes it before the relayed payload.
    pub fn encode(&self) -> Result<Vec<u8>, Hysteria2Error> {
        validate_address(&self.address)?;
        if self.padding.len() > MAX_PADDING_LENGTH {
            return Err(Hysteria2Error::PaddingTooLong);
        }
        let mut out = Vec::with_capacity(
            varint::encoded_len(FRAME_TYPE_TCP_REQUEST)
                + varint::encoded_len(self.address.len() as u64)
                + self.address.len()
                + varint::encoded_len(self.padding.len() as u64)
                + self.padding.len(),
        );
        varint::encode(FRAME_TYPE_TCP_REQUEST, &mut out)?;
        varint::encode(self.address.len() as u64, &mut out)?;
        out.extend_from_slice(self.address.as_bytes());
        varint::encode(self.padding.len() as u64, &mut out)?;
        out.extend_from_slice(&self.padding);
        Ok(out)
    }

    /// Decodes the request prefix and returns it with the number of consumed bytes.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), Hysteria2Error> {
        let (frame_type, mut offset) = varint::decode(bytes)?;
        if frame_type != FRAME_TYPE_TCP_REQUEST {
            return Err(Hysteria2Error::InvalidFrameType);
        }
        let (address_len, consumed) = varint::decode(&bytes[offset..])?;
        offset += consumed;
        let address_len =
            usize::try_from(address_len).map_err(|_| Hysteria2Error::AddressTooLong)?;
        if address_len == 0 {
            return Err(Hysteria2Error::AddressEmpty);
        }
        if address_len > MAX_ADDRESS_LENGTH {
            return Err(Hysteria2Error::AddressTooLong);
        }
        let address_end = offset
            .checked_add(address_len)
            .filter(|end| *end <= bytes.len())
            .ok_or(Hysteria2Error::PacketTooShort)?;
        let address = std::str::from_utf8(&bytes[offset..address_end])
            .map_err(|_| Hysteria2Error::InvalidAddress)?
            .to_owned();
        offset = address_end;
        let (padding_len, consumed) = varint::decode(&bytes[offset..])?;
        offset += consumed;
        let padding_len =
            usize::try_from(padding_len).map_err(|_| Hysteria2Error::PaddingTooLong)?;
        if padding_len > MAX_PADDING_LENGTH {
            return Err(Hysteria2Error::PaddingTooLong);
        }
        let padding_end = offset
            .checked_add(padding_len)
            .filter(|end| *end <= bytes.len())
            .ok_or(Hysteria2Error::PacketTooShort)?;
        let padding = bytes[offset..padding_end].to_vec();
        Ok((Self { address, padding }, padding_end))
    }
}

/// Decoded TCP relay response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpResponse {
    pub status: TcpStatus,
    pub message: String,
    pub padding: Vec<u8>,
}

impl TcpResponse {
    pub fn encode(&self) -> Result<Vec<u8>, Hysteria2Error> {
        if self.message.len() > MAX_MESSAGE_LENGTH {
            return Err(Hysteria2Error::MessageTooLong);
        }
        if self.padding.len() > MAX_PADDING_LENGTH {
            return Err(Hysteria2Error::PaddingTooLong);
        }
        let mut out = Vec::with_capacity(
            1 + varint::encoded_len(self.message.len() as u64)
                + self.message.len()
                + varint::encoded_len(self.padding.len() as u64)
                + self.padding.len(),
        );
        out.push(self.status.as_byte());
        varint::encode(self.message.len() as u64, &mut out)?;
        out.extend_from_slice(self.message.as_bytes());
        varint::encode(self.padding.len() as u64, &mut out)?;
        out.extend_from_slice(&self.padding);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), Hysteria2Error> {
        let status = *bytes.first().ok_or(Hysteria2Error::PacketTooShort)?;
        let status = TcpStatus::from_byte(status)?;
        let mut offset = 1;
        let (message_len, consumed) = varint::decode(&bytes[offset..])?;
        offset += consumed;
        let message_len =
            usize::try_from(message_len).map_err(|_| Hysteria2Error::MessageTooLong)?;
        if message_len > MAX_MESSAGE_LENGTH {
            return Err(Hysteria2Error::MessageTooLong);
        }
        let message_end = offset
            .checked_add(message_len)
            .filter(|end| *end <= bytes.len())
            .ok_or(Hysteria2Error::PacketTooShort)?;
        let message = std::str::from_utf8(&bytes[offset..message_end])
            .map_err(|_| Hysteria2Error::InvalidMessage)?
            .to_owned();
        offset = message_end;
        let (padding_len, consumed) = varint::decode(&bytes[offset..])?;
        offset += consumed;
        let padding_len =
            usize::try_from(padding_len).map_err(|_| Hysteria2Error::PaddingTooLong)?;
        if padding_len > MAX_PADDING_LENGTH {
            return Err(Hysteria2Error::PaddingTooLong);
        }
        let padding_end = offset
            .checked_add(padding_len)
            .filter(|end| *end <= bytes.len())
            .ok_or(Hysteria2Error::PacketTooShort)?;
        Ok((
            Self {
                status,
                message,
                padding: bytes[offset..padding_end].to_vec(),
            },
            padding_end,
        ))
    }
}

/// Reads one TCP relay request from an async stream.
pub async fn read_tcp_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<TcpRequest, Hysteria2Error> {
    let frame_type = read_varint(reader).await?;
    if frame_type != FRAME_TYPE_TCP_REQUEST {
        return Err(Hysteria2Error::InvalidFrameType);
    }
    let address_len =
        usize::try_from(read_varint(reader).await?).map_err(|_| Hysteria2Error::AddressTooLong)?;
    if address_len == 0 {
        return Err(Hysteria2Error::AddressEmpty);
    }
    if address_len > MAX_ADDRESS_LENGTH {
        return Err(Hysteria2Error::AddressTooLong);
    }
    let mut address = vec![0u8; address_len];
    reader
        .read_exact(&mut address)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let address = String::from_utf8(address).map_err(|_| Hysteria2Error::InvalidAddress)?;
    let padding_len =
        usize::try_from(read_varint(reader).await?).map_err(|_| Hysteria2Error::PaddingTooLong)?;
    if padding_len > MAX_PADDING_LENGTH {
        return Err(Hysteria2Error::PaddingTooLong);
    }
    let mut padding = vec![0u8; padding_len];
    reader
        .read_exact(&mut padding)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    Ok(TcpRequest { address, padding })
}

/// Reads one TCP relay response from an async stream.
pub async fn read_tcp_response<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<TcpResponse, Hysteria2Error> {
    let mut status = [0u8; 1];
    reader
        .read_exact(&mut status)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let status = TcpStatus::from_byte(status[0])?;
    let message_len =
        usize::try_from(read_varint(reader).await?).map_err(|_| Hysteria2Error::MessageTooLong)?;
    if message_len > MAX_MESSAGE_LENGTH {
        return Err(Hysteria2Error::MessageTooLong);
    }
    let mut message = vec![0u8; message_len];
    reader
        .read_exact(&mut message)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let message = String::from_utf8(message).map_err(|_| Hysteria2Error::InvalidMessage)?;
    let padding_len =
        usize::try_from(read_varint(reader).await?).map_err(|_| Hysteria2Error::PaddingTooLong)?;
    if padding_len > MAX_PADDING_LENGTH {
        return Err(Hysteria2Error::PaddingTooLong);
    }
    let mut padding = vec![0u8; padding_len];
    reader
        .read_exact(&mut padding)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    Ok(TcpResponse {
        status,
        message,
        padding,
    })
}

/// Writes one TCP relay response to an async stream.
pub async fn write_tcp_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &TcpResponse,
) -> Result<(), Hysteria2Error> {
    writer
        .write_all(&response.encode()?)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)
}

/// Encodes the `0x402` prefix for a Hysteria2 Virtual LAN bidirectional stream.
pub fn encode_vlan_stream_header(vlan_id: &str) -> Result<Vec<u8>, Hysteria2Error> {
    crate::vlan_wire::validate_vlan_id(vlan_id).map_err(|_| Hysteria2Error::InvalidAddress)?;
    let mut out = Vec::with_capacity(
        varint::encoded_len(FRAME_TYPE_XP_VLAN)
            + varint::encoded_len(vlan_id.len() as u64)
            + vlan_id.len(),
    );
    varint::encode(FRAME_TYPE_XP_VLAN, &mut out)?;
    varint::encode(vlan_id.len() as u64, &mut out)?;
    out.extend_from_slice(vlan_id.as_bytes());
    Ok(out)
}

/// Reads the `0x402` prefix of a Hysteria2 Virtual LAN bidirectional stream.
pub async fn read_vlan_stream_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<String, Hysteria2Error> {
    let frame_type = read_varint(reader).await?;
    if frame_type != FRAME_TYPE_XP_VLAN {
        return Err(Hysteria2Error::InvalidFrameType);
    }
    let len =
        usize::try_from(read_varint(reader).await?).map_err(|_| Hysteria2Error::AddressTooLong)?;
    if len == 0 {
        return Err(Hysteria2Error::AddressEmpty);
    }
    if len > 64 {
        return Err(Hysteria2Error::AddressTooLong);
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let vlan_id = String::from_utf8(buf).map_err(|_| Hysteria2Error::InvalidAddress)?;
    crate::vlan_wire::validate_vlan_id(&vlan_id).map_err(|_| Hysteria2Error::InvalidAddress)?;
    Ok(vlan_id)
}

async fn read_varint<R: AsyncRead + Unpin>(reader: &mut R) -> Result<u64, Hysteria2Error> {
    let mut first = [0u8; 1];
    reader
        .read_exact(&mut first)
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let width = 1usize << (first[0] >> 6);
    let mut bytes = [0u8; 8];
    bytes[0] = first[0];
    reader
        .read_exact(&mut bytes[1..width])
        .await
        .map_err(|_| Hysteria2Error::PacketTooShort)?;
    let (value, _) = varint::decode(&bytes[..width])?;
    Ok(value)
}

fn validate_address(address: &str) -> Result<(), Hysteria2Error> {
    if address.is_empty() {
        return Err(Hysteria2Error::AddressEmpty);
    }
    if address.len() > MAX_ADDRESS_LENGTH {
        return Err(Hysteria2Error::AddressTooLong);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_request_round_trips_with_padding() {
        let request = TcpRequest {
            address: "example.com:443".to_owned(),
            padding: vec![7; 33],
        };
        let encoded = request.encode().expect("encode");
        let (decoded, consumed) = TcpRequest::decode(&encoded).expect("decode");
        assert_eq!(decoded, request);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn tcp_request_leaves_payload_untouched() {
        let request = TcpRequest {
            address: "127.0.0.1:80".to_owned(),
            padding: Vec::new(),
        };
        let mut encoded = request.encode().expect("encode");
        let prefix_len = encoded.len();
        encoded.extend_from_slice(b"payload");
        let (decoded, consumed) = TcpRequest::decode(&encoded).expect("decode");
        assert_eq!(decoded, request);
        assert_eq!(consumed, prefix_len);
        assert_eq!(&encoded[consumed..], b"payload");
    }

    #[test]
    fn tcp_request_rejects_wrong_frame_type() {
        let mut encoded = TcpRequest {
            address: "a:1".to_owned(),
            padding: Vec::new(),
        }
        .encode()
        .expect("encode");
        encoded[0] = 0x00;
        assert!(matches!(
            TcpRequest::decode(&encoded),
            Err(Hysteria2Error::InvalidFrameType)
        ));
    }

    #[test]
    fn tcp_request_rejects_empty_and_oversized_addresses() {
        let empty = TcpRequest {
            address: String::new(),
            padding: Vec::new(),
        };
        assert!(matches!(empty.encode(), Err(Hysteria2Error::AddressEmpty)));
        let oversized = TcpRequest {
            address: "a".repeat(MAX_ADDRESS_LENGTH + 1),
            padding: Vec::new(),
        };
        assert!(matches!(
            oversized.encode(),
            Err(Hysteria2Error::AddressTooLong)
        ));
    }

    #[test]
    fn tcp_response_round_trips_ok_and_error() {
        for status in [TcpStatus::Ok, TcpStatus::Error] {
            let response = TcpResponse {
                status,
                message: if status == TcpStatus::Ok {
                    String::new()
                } else {
                    "dial failed".to_owned()
                },
                padding: vec![1, 2, 3],
            };
            let encoded = response.encode().expect("encode");
            let (decoded, consumed) = TcpResponse::decode(&encoded).expect("decode");
            assert_eq!(decoded, response);
            assert_eq!(consumed, encoded.len());
        }
    }

    #[test]
    fn tcp_response_rejects_unknown_status() {
        let mut encoded = TcpResponse {
            status: TcpStatus::Ok,
            message: String::new(),
            padding: Vec::new(),
        }
        .encode()
        .expect("encode");
        encoded[0] = 2;
        assert!(matches!(
            TcpResponse::decode(&encoded),
            Err(Hysteria2Error::InvalidStatus)
        ));
    }

    #[test]
    fn tcp_response_decode_rejects_non_utf8_message() {
        // Status, one-byte message length, invalid UTF-8, zero padding.
        assert!(matches!(
            TcpResponse::decode(&[0, 1, 0xff, 0]),
            Err(Hysteria2Error::InvalidMessage)
        ));
    }

    #[test]
    fn tcp_response_rejects_truncated_message() {
        let mut encoded = TcpResponse {
            status: TcpStatus::Error,
            message: "boom".to_owned(),
            padding: Vec::new(),
        }
        .encode()
        .expect("encode");
        encoded.truncate(encoded.len() - 1);
        assert!(matches!(
            TcpResponse::decode(&encoded),
            Err(Hysteria2Error::PacketTooShort)
        ));
    }

    #[tokio::test]
    async fn vlan_stream_header_round_trips_and_validates_id() {
        let encoded = encode_vlan_stream_header("office-01").unwrap();
        let mut cursor = std::io::Cursor::new(encoded);
        assert_eq!(
            read_vlan_stream_header(&mut cursor).await.unwrap(),
            "office-01"
        );
        assert!(encode_vlan_stream_header("INVALID").is_err());

        let mut wrong = Vec::new();
        varint::encode(FRAME_TYPE_TCP_REQUEST, &mut wrong).unwrap();
        varint::encode(4, &mut wrong).unwrap();
        wrong.extend_from_slice(b"home");
        assert_eq!(
            read_vlan_stream_header(&mut std::io::Cursor::new(wrong)).await,
            Err(Hysteria2Error::InvalidFrameType)
        );
    }
}
