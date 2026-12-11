//! QUIC variable-length integers (RFC 9000 §16).
//!
//! Hysteria2 frames carry their fields as QUIC varints. The decoder accepts any
//! valid width and the encoder always emits the shortest form.

use super::Hysteria2Error;

/// Maximum value representable by a QUIC varint.
pub const MAX: u64 = (1 << 62) - 1;

/// Number of bytes the shortest encoding of `value` occupies.
pub fn encoded_len(value: u64) -> usize {
    match value {
        0..=63 => 1,
        64..=16383 => 2,
        16384..=1_073_741_823 => 4,
        _ => 8,
    }
}

/// Appends the shortest QUIC varint encoding of `value`.
pub fn encode(value: u64, out: &mut Vec<u8>) -> Result<(), Hysteria2Error> {
    if value > MAX {
        return Err(Hysteria2Error::VarIntOverflow);
    }
    match encoded_len(value) {
        1 => out.push(value as u8),
        2 => out.extend_from_slice(&(value as u16 | 0x4000).to_be_bytes()),
        4 => out.extend_from_slice(&(value as u32 | 0x8000_0000).to_be_bytes()),
        _ => out.extend_from_slice(&(value | 0xc000_0000_0000_0000).to_be_bytes()),
    }
    Ok(())
}

/// Decodes one QUIC varint and returns `(value, bytes_consumed)`.
pub fn decode(bytes: &[u8]) -> Result<(u64, usize), Hysteria2Error> {
    let Some(first) = bytes.first().copied() else {
        return Err(Hysteria2Error::PacketTooShort);
    };
    let width = 1usize << (first >> 6);
    if bytes.len() < width {
        return Err(Hysteria2Error::PacketTooShort);
    }
    let mut value = u64::from(first & 0x3f);
    for byte in &bytes[1..width] {
        value = (value << 8) | u64::from(*byte);
    }
    Ok((value, width))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(value: u64) -> usize {
        let mut encoded = Vec::new();
        encode(value, &mut encoded).expect("encode");
        let (decoded, consumed) = decode(&encoded).expect("decode");
        assert_eq!(decoded, value);
        assert_eq!(consumed, encoded.len());
        assert_eq!(consumed, encoded_len(value));
        consumed
    }

    #[test]
    fn encodes_each_width_at_its_boundaries() {
        assert_eq!(round_trip(0), 1);
        assert_eq!(round_trip(63), 1);
        assert_eq!(round_trip(64), 2);
        assert_eq!(round_trip(16_383), 2);
        assert_eq!(round_trip(16_384), 4);
        assert_eq!(round_trip(1_073_741_823), 4);
        assert_eq!(round_trip(1_073_741_824), 8);
        assert_eq!(round_trip(MAX), 8);
    }

    #[test]
    fn rejects_values_above_the_varint_range() {
        let mut out = Vec::new();
        assert!(matches!(
            encode(MAX + 1, &mut out),
            Err(Hysteria2Error::VarIntOverflow)
        ));
    }

    #[test]
    fn rejects_truncated_values() {
        assert!(matches!(decode(&[]), Err(Hysteria2Error::PacketTooShort)));
        assert!(matches!(
            decode(&[0x40]),
            Err(Hysteria2Error::PacketTooShort)
        ));
        assert!(matches!(
            decode(&[0x80, 0, 0]),
            Err(Hysteria2Error::PacketTooShort)
        ));
    }

    #[test]
    fn accepts_non_minimal_encodings() {
        let (value, consumed) = decode(&[0x40, 0x01]).expect("decode");
        assert_eq!(value, 1);
        assert_eq!(consumed, 2);
    }
}
