//! Hysteria2 UDP relay datagrams.
//!
//! ```text
//! u32 session_id | u16 packet_id | u8 fragment_id | u8 fragment_count
//! | varint address_len | address | payload
//! ```
//!
//! One UDP payload above the datagram budget is split into fragments that share
//! `(session_id, packet_id)` and must all arrive before relay.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::{Hysteria2Error, MAX_ADDRESS_LENGTH, MAX_DATAGRAM_FRAME_SIZE, MAX_UDP_PAYLOAD, varint};

/// One Hysteria2 UDP relay datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpPacket {
    pub session_id: u32,
    pub packet_id: u16,
    pub fragment_id: u8,
    pub fragment_count: u8,
    pub address: String,
    pub payload: Vec<u8>,
}

impl UdpPacket {
    pub fn encode(&self) -> Result<Vec<u8>, Hysteria2Error> {
        validate_fragment(self.fragment_id, self.fragment_count)?;
        validate_address(&self.address)?;
        if self.payload.len() > MAX_UDP_PAYLOAD {
            return Err(Hysteria2Error::PayloadTooLarge);
        }
        let mut out = Vec::with_capacity(
            8 + varint::encoded_len(self.address.len() as u64)
                + self.address.len()
                + self.payload.len(),
        );
        out.extend_from_slice(&self.session_id.to_be_bytes());
        out.extend_from_slice(&self.packet_id.to_be_bytes());
        out.push(self.fragment_id);
        out.push(self.fragment_count);
        varint::encode(self.address.len() as u64, &mut out)?;
        out.extend_from_slice(self.address.as_bytes());
        out.extend_from_slice(&self.payload);
        if out.len() > MAX_DATAGRAM_FRAME_SIZE {
            return Err(Hysteria2Error::DatagramTooLarge);
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Hysteria2Error> {
        if bytes.len() < 8 {
            return Err(Hysteria2Error::PacketTooShort);
        }
        if bytes.len() > MAX_DATAGRAM_FRAME_SIZE {
            return Err(Hysteria2Error::DatagramTooLarge);
        }
        let session_id = u32::from_be_bytes(bytes[0..4].try_into().expect("length checked"));
        let packet_id = u16::from_be_bytes(bytes[4..6].try_into().expect("length checked"));
        let fragment_id = bytes[6];
        let fragment_count = bytes[7];
        validate_fragment(fragment_id, fragment_count)?;
        let (address_len, consumed) = varint::decode(&bytes[8..])?;
        let offset = 8 + consumed;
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
        let payload = bytes[address_end..].to_vec();
        if payload.len() > MAX_UDP_PAYLOAD {
            return Err(Hysteria2Error::PayloadTooLarge);
        }
        Ok(Self {
            session_id,
            packet_id,
            fragment_id,
            fragment_count,
            address,
            payload,
        })
    }

    /// Splits one payload into datagrams no larger than `max_datagram_size`.
    pub fn encode_fragments(
        &self,
        max_datagram_size: usize,
    ) -> Result<Vec<Vec<u8>>, Hysteria2Error> {
        validate_address(&self.address)?;
        if self.payload.len() > MAX_UDP_PAYLOAD {
            return Err(Hysteria2Error::PayloadTooLarge);
        }
        let overhead = 8 + varint::encoded_len(self.address.len() as u64) + self.address.len();
        if max_datagram_size < overhead
            || (max_datagram_size == overhead && !self.payload.is_empty())
            || max_datagram_size > MAX_DATAGRAM_FRAME_SIZE
        {
            return Err(Hysteria2Error::DatagramTooLarge);
        }
        let chunk = max_datagram_size - overhead;
        let fragment_count = if self.payload.is_empty() {
            1
        } else {
            self.payload.len().div_ceil(chunk)
        };
        let fragment_count =
            u8::try_from(fragment_count).map_err(|_| Hysteria2Error::DatagramTooLarge)?;
        let mut out = Vec::with_capacity(usize::from(fragment_count));
        for fragment_id in 0..fragment_count {
            let start = usize::from(fragment_id) * chunk;
            let end = (start + chunk).min(self.payload.len());
            let packet = Self {
                session_id: self.session_id,
                packet_id: self.packet_id,
                fragment_id,
                fragment_count,
                address: self.address.clone(),
                payload: self.payload[start..end].to_vec(),
            };
            out.push(packet.encode()?);
        }
        Ok(out)
    }
}

/// A complete payload after fragment reassembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledUdp {
    pub session_id: u32,
    pub packet_id: u16,
    pub address: String,
    pub payload: Vec<u8>,
}

struct Partial {
    address: String,
    fragment_count: u8,
    received: u8,
    fragments: Vec<Option<Vec<u8>>>,
    created: Instant,
}

/// Bounded fragment reassembly state, one entry per `(session_id, packet_id)`.
pub struct Reassembler {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<(u32, u16), Partial>,
}

impl Reassembler {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl,
            entries: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Accepts one fragment and returns the reassembled payload once complete.
    pub fn insert(&mut self, packet: UdpPacket) -> Result<Option<ReassembledUdp>, Hysteria2Error> {
        validate_fragment(packet.fragment_id, packet.fragment_count)?;
        if packet.fragment_count == 1 {
            return Ok(Some(ReassembledUdp {
                session_id: packet.session_id,
                packet_id: packet.packet_id,
                address: packet.address,
                payload: packet.payload,
            }));
        }
        self.expire();
        let key = (packet.session_id, packet.packet_id);
        let entry = self.entries.entry(key).or_insert_with(|| Partial {
            address: packet.address.clone(),
            fragment_count: packet.fragment_count,
            received: 0,
            fragments: vec![None; usize::from(packet.fragment_count)],
            created: Instant::now(),
        });
        if entry.fragment_count != packet.fragment_count || entry.address != packet.address {
            self.entries.insert(
                key,
                Partial {
                    address: packet.address.clone(),
                    fragment_count: packet.fragment_count,
                    received: 0,
                    fragments: vec![None; usize::from(packet.fragment_count)],
                    created: Instant::now(),
                },
            );
        }
        let entry = self.entries.get_mut(&key).expect("entry inserted");
        let slot = usize::from(packet.fragment_id);
        if entry.fragments[slot].is_none() {
            entry.fragments[slot] = Some(packet.payload);
            entry.received += 1;
        }
        if entry.received < entry.fragment_count {
            self.evict_if_over_capacity();
            return Ok(None);
        }
        let finished = self.entries.remove(&key).expect("entry present");
        let mut payload = Vec::new();
        for fragment in finished.fragments {
            payload.extend(fragment.ok_or(Hysteria2Error::InvalidFragment)?);
        }
        if payload.len() > MAX_UDP_PAYLOAD {
            return Err(Hysteria2Error::PayloadTooLarge);
        }
        Ok(Some(ReassembledUdp {
            session_id: key.0,
            packet_id: key.1,
            address: finished.address,
            payload,
        }))
    }

    fn expire(&mut self) {
        if self.ttl.is_zero() {
            self.entries.clear();
            return;
        }
        let now = Instant::now();
        self.entries
            .retain(|_, entry| now.duration_since(entry.created) < self.ttl);
    }

    fn evict_if_over_capacity(&mut self) {
        while self.entries.len() > self.capacity {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.created)
                .map(|(key, _)| *key)
            else {
                return;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn validate_fragment(fragment_id: u8, fragment_count: u8) -> Result<(), Hysteria2Error> {
    if fragment_count == 0 || fragment_id >= fragment_count {
        return Err(Hysteria2Error::InvalidFragment);
    }
    Ok(())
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

    fn packet(payload: &[u8]) -> UdpPacket {
        UdpPacket {
            session_id: 7,
            packet_id: 9,
            fragment_id: 0,
            fragment_count: 1,
            address: "example.com:53".to_owned(),
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn single_datagram_round_trips() {
        let encoded = packet(b"query").encode().expect("encode");
        let decoded = UdpPacket::decode(&encoded).expect("decode");
        assert_eq!(decoded, packet(b"query"));
    }

    #[test]
    fn decoder_rejects_short_and_oversized_input() {
        let encoded = packet(b"query").encode().expect("encode");
        assert!(matches!(
            UdpPacket::decode(&encoded[..7]),
            Err(Hysteria2Error::PacketTooShort)
        ));
        let oversized = vec![0u8; MAX_DATAGRAM_FRAME_SIZE + 1];
        assert!(matches!(
            UdpPacket::decode(&oversized),
            Err(Hysteria2Error::DatagramTooLarge)
        ));
    }

    #[test]
    fn fragments_reassemble_in_order() {
        let mut original = packet(b"a");
        original.payload = (0..MAX_UDP_PAYLOAD as u32)
            .map(|value| value as u8)
            .collect();
        let encoded = original.encode_fragments(300).expect("fragment");
        assert!(encoded.len() > 1);
        let mut reassembler = Reassembler::new(8, Duration::from_secs(60));
        let mut completed = None;
        for bytes in encoded {
            let packet = UdpPacket::decode(&bytes).expect("decode fragment");
            if let Some(payload) = reassembler.insert(packet).expect("insert") {
                completed = Some(payload);
            }
        }
        let completed = completed.expect("complete");
        assert_eq!(completed.payload, original.payload);
        assert_eq!(completed.address, original.address);
        assert!(reassembler.is_empty());
    }

    #[test]
    fn missing_fragment_keeps_state_and_duplicates_do_not_count() {
        let mut original = packet(b"");
        original.payload = vec![1; 600];
        let encoded = original.encode_fragments(400).expect("fragment");
        assert_eq!(encoded.len(), 2);
        let mut reassembler = Reassembler::new(8, Duration::from_secs(60));
        let first = UdpPacket::decode(&encoded[0]).expect("decode");
        assert!(reassembler.insert(first.clone()).expect("insert").is_none());
        assert!(reassembler.insert(first).expect("duplicate").is_none());
        assert_eq!(reassembler.len(), 1);
    }

    #[test]
    fn conflicting_fragment_identity_resets_state() {
        let mut original = packet(b"");
        original.payload = vec![1; 600];
        let encoded = original.encode_fragments(400).expect("fragment");
        let mut reassembler = Reassembler::new(8, Duration::from_secs(60));
        let mut first = UdpPacket::decode(&encoded[0]).expect("decode");
        reassembler.insert(first.clone()).expect("insert");
        first.address = "other.example:53".to_owned();
        assert!(reassembler.insert(first).expect("reset").is_none());
        assert_eq!(reassembler.len(), 1);
    }

    #[test]
    fn capacity_evicts_the_oldest_session() {
        let mut reassembler = Reassembler::new(1, Duration::from_secs(60));
        for session_id in 0..3 {
            let mut first = UdpPacket::decode(
                &packet(&vec![1; 600])
                    .encode_fragments(400)
                    .expect("fragment")[0],
            )
            .expect("decode");
            first.session_id = session_id;
            reassembler.insert(first).expect("insert");
            assert_eq!(reassembler.len(), 1);
        }
    }

    #[test]
    fn empty_payload_fits_exact_header_budget() {
        let packet = UdpPacket {
            session_id: 1,
            packet_id: 1,
            fragment_id: 0,
            fragment_count: 1,
            address: "localhost:53".to_string(),
            payload: Vec::new(),
        };
        let wire = packet.encode().unwrap();
        let frames = packet.encode_fragments(wire.len()).unwrap();
        assert_eq!(frames, vec![wire.clone()]);
        let nonempty = UdpPacket {
            payload: vec![1],
            ..packet
        };
        assert!(matches!(
            nonempty.encode_fragments(wire.len()),
            Err(Hysteria2Error::DatagramTooLarge)
        ));
    }

    #[test]
    fn empty_payload_still_encodes_one_fragment() {
        let encoded = packet(b"").encode_fragments(1200).expect("fragment");
        assert_eq!(encoded.len(), 1);
        let decoded = UdpPacket::decode(&encoded[0]).expect("decode");
        assert!(decoded.payload.is_empty());
        assert_eq!(decoded.fragment_count, 1);
    }
}
