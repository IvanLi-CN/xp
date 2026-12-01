//! Shadowsocks 2022 UDP packet layout.
//!
//! ```text
//! request  = ECB(iPSK, sid|pid) | EIH | type=0 | timestamp
//!          | padding_len | padding | address | payload | tag
//! response = ECB(uPSK, sid|pid) | type=1 | timestamp | client_sid
//!          | padding_len | padding | address | payload | tag
//! ```
//!
//! The first 16 plaintext bytes are the AES-ECB-encrypted session/packet block and
//! also supply the AEAD nonce; the payload is authenticated with
//! `shadowsocks_crypto::v2::udp::UdpCipher`.

use aes::{
    Aes128, Block,
    cipher::{BlockDecrypt, BlockEncrypt, KeyInit},
};
use shadowsocks_crypto::{CipherKind, v2::udp::UdpCipher};

use super::{
    ClientConfig, EIH_LEN, PSK_LEN, ServerConfig, Ss2022Error, TAG_LEN, UserIndex, codec, eih,
    random,
};
use super::{SsAddress, replay::ReplayCache};

const METHOD: CipherKind = CipherKind::AEAD2022_BLAKE3_AES_128_GCM;
const CLIENT_SOCKET_TYPE: u8 = 0;
const SERVER_SOCKET_TYPE: u8 = 1;
const BLOCK_LEN: usize = 16;
const NONCE_LEN: usize = 12;
/// Smallest serialized address: ATYP + length byte + one-character domain + port.
const MIN_ADDRESS_LEN: usize = 5;

fn aes128(key: &[u8; PSK_LEN]) -> Result<Aes128, Ss2022Error> {
    Aes128::new_from_slice(key).map_err(|_| Ss2022Error::InvalidMethod)
}

fn ecb_encrypt(key: &[u8; PSK_LEN], block: &mut [u8]) -> Result<(), Ss2022Error> {
    let mut value = [0u8; BLOCK_LEN];
    value.copy_from_slice(block);
    let mut value = Block::from(value);
    aes128(key)?.encrypt_block(&mut value);
    block.copy_from_slice(value.as_slice());
    Ok(())
}

fn ecb_decrypt(key: &[u8; PSK_LEN], block: &mut [u8]) -> Result<(), Ss2022Error> {
    let mut value = [0u8; BLOCK_LEN];
    value.copy_from_slice(block);
    let mut value = Block::from(value);
    aes128(key)?.decrypt_block(&mut value);
    block.copy_from_slice(value.as_slice());
    Ok(())
}

fn be_u64(bytes: &[u8]) -> Result<u64, Ss2022Error> {
    let mut value = [0u8; 8];
    value.copy_from_slice(bytes);
    Ok(u64::from_be_bytes(value))
}

fn nonce_from(block: &[u8]) -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&block[4..BLOCK_LEN]);
    nonce
}

/// Decrypted client datagram.
#[derive(Debug)]
pub struct UdpRequest {
    pub user_id: String,
    pub target: SsAddress,
    pub payload: Vec<u8>,
    /// Session identity chosen by the client. Responses must echo it so the client can
    /// demultiplex them, and one server-side association is keyed by it.
    pub client_session_id: u64,
}

/// Server response identifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UdpResponseControl {
    pub server_session_id: u64,
    pub packet_id: u64,
    pub client_session_id: u64,
}

/// Decode one client datagram, authenticating the endpoint and user first.
pub fn decode_udp_request(
    cfg: &ServerConfig,
    replay: &ReplayCache,
    packet: &mut [u8],
) -> Result<UdpRequest, Ss2022Error> {
    let index = UserIndex::build(cfg);
    decode_udp_request_with_index(cfg, &index, replay, packet)
}

/// Decode using a prebuilt [`UserIndex`].
pub fn decode_udp_request_with_index(
    cfg: &ServerConfig,
    index: &UserIndex,
    replay: &ReplayCache,
    packet: &mut [u8],
) -> Result<UdpRequest, Ss2022Error> {
    decode_udp_request_at(cfg, index, replay, packet, random::now_secs())
}

fn decode_udp_request_at(
    cfg: &ServerConfig,
    index: &UserIndex,
    replay: &ReplayCache,
    packet: &mut [u8],
    now: u64,
) -> Result<UdpRequest, Ss2022Error> {
    let minimum = BLOCK_LEN + EIH_LEN + 1 + 8 + 2 + TAG_LEN + MIN_ADDRESS_LEN;
    if packet.len() < minimum {
        return Err(Ss2022Error::PacketTooShort);
    }
    let mut session_block = [0u8; BLOCK_LEN];
    session_block.copy_from_slice(&packet[..BLOCK_LEN]);
    ecb_decrypt(&cfg.server_psk, &mut session_block)?;
    let session_id = be_u64(&session_block[..8])?;

    let mut identity = [0u8; EIH_LEN];
    identity.copy_from_slice(&packet[BLOCK_LEN..BLOCK_LEN + EIH_LEN]);
    let hash = eih::decrypt_udp(&cfg.server_psk, &identity, &session_block)?;
    let user = index.lookup(cfg, &hash).ok_or(Ss2022Error::UnknownUser)?;
    let cipher = UdpCipher::new(METHOD, &user.psk, session_id);
    let nonce = nonce_from(&session_block);
    if !cipher.decrypt_packet(&nonce, &mut packet[BLOCK_LEN + EIH_LEN..]) {
        return Err(Ss2022Error::DecryptData);
    }

    let end = packet.len() - TAG_LEN;
    let data = &packet[..end];
    let mut pos = 0;
    codec::get_u64(data, &mut pos)?;
    codec::get_u64(data, &mut pos)?;
    pos += EIH_LEN;
    if codec::get_u8(data, &mut pos)? != CLIENT_SOCKET_TYPE {
        return Err(Ss2022Error::InvalidStreamType);
    }
    let timestamp = codec::get_u64(data, &mut pos)?;
    if !random::timestamp_valid(timestamp, now) {
        return Err(Ss2022Error::InvalidTimestamp);
    }
    let padding = codec::get_u16(data, &mut pos)? as usize;
    pos = pos
        .checked_add(padding)
        .ok_or(Ss2022Error::InvalidPadding)?;
    if pos > data.len() {
        return Err(Ss2022Error::InvalidPadding);
    }
    let (target, consumed) = SsAddress::read_from(&data[pos..])?;
    pos += consumed;
    let payload = data[pos..].to_vec();

    if !replay.check_and_insert(&session_block) {
        return Err(Ss2022Error::ReplayDetected);
    }
    Ok(UdpRequest {
        user_id: user.user_id.clone(),
        target,
        payload,
        client_session_id: session_id,
    })
}

/// Encode one client datagram for `target`.
pub fn encode_udp_request(
    cfg: &ClientConfig,
    target: &SsAddress,
    payload: &[u8],
) -> Result<Vec<u8>, Ss2022Error> {
    let padding = random::padding_size(payload.len())?;
    let session_id = random::random_u64()?;
    let packet_id = random::random_u64()?;
    encode_udp_request_fields(cfg, target, payload, session_id, packet_id, padding)
}

fn encode_udp_request_fields(
    cfg: &ClientConfig,
    target: &SsAddress,
    payload: &[u8],
    session_id: u64,
    packet_id: u64,
    padding: usize,
) -> Result<Vec<u8>, Ss2022Error> {
    let mut session_block = [0u8; BLOCK_LEN];
    session_block[..8].copy_from_slice(&session_id.to_be_bytes());
    session_block[8..].copy_from_slice(&packet_id.to_be_bytes());
    let identity = eih::encrypt_udp(&cfg.server_psk, &cfg.user_psk, &session_block)?;
    let mut header = session_block.to_vec();
    header.extend_from_slice(&identity);
    header.push(CLIENT_SOCKET_TYPE);
    header.extend_from_slice(&random::now_secs().to_be_bytes());
    header.extend_from_slice(&(padding as u16).to_be_bytes());
    header.resize(header.len() + padding, 0);
    target.write_to(&mut header)?;
    header.extend_from_slice(payload);
    header.resize(header.len() + TAG_LEN, 0);

    let cipher = UdpCipher::new(METHOD, &cfg.user_psk, session_id);
    let nonce = nonce_from(&session_block);
    cipher.encrypt_packet(&nonce, &mut header[BLOCK_LEN + EIH_LEN..]);
    ecb_encrypt(&cfg.server_psk, &mut header[..BLOCK_LEN])?;
    Ok(header)
}

/// Encode one server datagram for `target`.
pub fn encode_udp_response(
    user_psk: &[u8; PSK_LEN],
    target: &SsAddress,
    control: &UdpResponseControl,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), Ss2022Error> {
    let padding = random::padding_size(payload.len())?;
    let start = out.len();
    let mut session_block = [0u8; BLOCK_LEN];
    session_block[..8].copy_from_slice(&control.server_session_id.to_be_bytes());
    session_block[8..].copy_from_slice(&control.packet_id.to_be_bytes());
    out.extend_from_slice(&session_block);
    out.push(SERVER_SOCKET_TYPE);
    out.extend_from_slice(&random::now_secs().to_be_bytes());
    out.extend_from_slice(&control.client_session_id.to_be_bytes());
    out.extend_from_slice(&(padding as u16).to_be_bytes());
    out.resize(out.len() + padding, 0);
    target.write_to(out)?;
    out.extend_from_slice(payload);
    out.resize(out.len() + TAG_LEN, 0);

    let cipher = UdpCipher::new(METHOD, user_psk, control.server_session_id);
    let nonce = nonce_from(&session_block);
    cipher.encrypt_packet(&nonce, &mut out[start + BLOCK_LEN..]);
    ecb_encrypt(user_psk, &mut out[start..start + BLOCK_LEN])?;
    Ok(())
}

/// Decode one server datagram.
pub fn decode_udp_response(
    cfg: &ClientConfig,
    packet: &mut [u8],
) -> Result<(SsAddress, Vec<u8>), Ss2022Error> {
    let (target, payload, _) = decode_udp_response_with_control(cfg, packet)?;
    Ok((target, payload))
}

/// Decode one server datagram and keep the identifiers the client needs to match it.
pub fn decode_udp_response_with_control(
    cfg: &ClientConfig,
    packet: &mut [u8],
) -> Result<(SsAddress, Vec<u8>, UdpResponseControl), Ss2022Error> {
    decode_udp_response_with_control_at(cfg, packet, random::now_secs())
}

fn decode_udp_response_with_control_at(
    cfg: &ClientConfig,
    packet: &mut [u8],
    now: u64,
) -> Result<(SsAddress, Vec<u8>, UdpResponseControl), Ss2022Error> {
    let minimum = BLOCK_LEN + 1 + 8 + 8 + 2 + TAG_LEN + MIN_ADDRESS_LEN;
    if packet.len() < minimum {
        return Err(Ss2022Error::PacketTooShort);
    }
    let mut session_block = [0u8; BLOCK_LEN];
    session_block.copy_from_slice(&packet[..BLOCK_LEN]);
    ecb_decrypt(&cfg.user_psk, &mut session_block)?;
    packet[..BLOCK_LEN].copy_from_slice(&session_block);
    let server_session_id = be_u64(&session_block[..8])?;
    let packet_id = be_u64(&session_block[8..BLOCK_LEN])?;
    let cipher = UdpCipher::new(METHOD, &cfg.user_psk, server_session_id);
    let nonce = nonce_from(&session_block);
    if !cipher.decrypt_packet(&nonce, &mut packet[BLOCK_LEN..]) {
        return Err(Ss2022Error::DecryptData);
    }

    let end = packet.len() - TAG_LEN;
    let data = &packet[..end];
    let mut pos = 0;
    codec::get_u64(data, &mut pos)?;
    codec::get_u64(data, &mut pos)?;
    if codec::get_u8(data, &mut pos)? != SERVER_SOCKET_TYPE {
        return Err(Ss2022Error::InvalidStreamType);
    }
    let timestamp = codec::get_u64(data, &mut pos)?;
    if !random::timestamp_valid(timestamp, now) {
        return Err(Ss2022Error::InvalidTimestamp);
    }
    let client_session_id = codec::get_u64(data, &mut pos)?;
    let padding = codec::get_u16(data, &mut pos)? as usize;
    pos = pos
        .checked_add(padding)
        .ok_or(Ss2022Error::InvalidPadding)?;
    if pos > data.len() {
        return Err(Ss2022Error::InvalidPadding);
    }
    let (target, consumed) = SsAddress::read_from(&data[pos..])?;
    pos += consumed;
    Ok((
        target,
        data[pos..].to_vec(),
        UdpResponseControl {
            server_session_id,
            packet_id,
            client_session_id,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ss2022::{REPLAY_CAPACITY, REPLAY_TTL_SECS, ServerUser};

    const SERVER_PSK: [u8; PSK_LEN] = [1; PSK_LEN];
    const USER_PSK: [u8; PSK_LEN] = [2; PSK_LEN];

    fn server() -> ServerConfig {
        ServerConfig {
            server_psk: SERVER_PSK,
            users: vec![ServerUser {
                user_id: "user-a".into(),
                psk: USER_PSK,
            }],
        }
    }

    fn client() -> ClientConfig {
        ClientConfig {
            server_psk: SERVER_PSK,
            user_psk: USER_PSK,
        }
    }

    fn cache() -> ReplayCache {
        ReplayCache::new(REPLAY_CAPACITY, Duration::from_secs(REPLAY_TTL_SECS))
    }

    fn domain() -> SsAddress {
        SsAddress::Domain("example.test".into(), 443)
    }

    #[test]
    fn udp_request_roundtrip_preserves_user_target_and_payload() {
        let target = domain();
        let mut packet = encode_udp_request(&client(), &target, b"hello").unwrap();
        let request = decode_udp_request(&server(), &cache(), &mut packet).unwrap();
        assert_eq!(request.user_id, "user-a");
        assert_eq!(request.target, target);
        assert_eq!(request.payload, b"hello");
    }

    #[test]
    fn udp_request_skips_padding() {
        let mut packet =
            encode_udp_request_fields(&client(), &domain(), b"hello", 7, 9, 137).unwrap();
        let request = decode_udp_request(&server(), &cache(), &mut packet).unwrap();
        assert_eq!(request.payload, b"hello");
        assert_eq!(request.client_session_id, 7);
    }

    #[test]
    fn udp_response_roundtrip_echoes_session_identifiers() {
        let control = UdpResponseControl {
            server_session_id: 0x0102_0304_0506_0708,
            packet_id: 11,
            client_session_id: 0x1112_1314_1516_1718,
        };
        let mut packet = Vec::new();
        encode_udp_response(&USER_PSK, &domain(), &control, b"pong", &mut packet).unwrap();
        let (target, payload) = decode_udp_response(&client(), &mut packet).unwrap();
        assert_eq!(target, domain());
        assert_eq!(payload, b"pong");
        assert_eq!(be_u64(&packet[..8]).unwrap(), control.server_session_id);
        assert_eq!(be_u64(&packet[8..16]).unwrap(), control.packet_id);
        assert_eq!(be_u64(&packet[25..33]).unwrap(), control.client_session_id);
    }

    #[test]
    fn udp_shortest_domain_request_roundtrips() {
        let target = SsAddress::Domain("a".into(), 53);
        let mut packet = encode_udp_request(&client(), &target, b"x").unwrap();
        let request = decode_udp_request(&server(), &cache(), &mut packet).unwrap();
        assert_eq!(request.target, target);
        assert_eq!(request.payload, b"x");
    }

    #[test]
    fn udp_response_with_shortest_domain_decodes() {
        let target = SsAddress::Domain("a".into(), 1);
        let control = UdpResponseControl {
            server_session_id: 5,
            packet_id: 6,
            client_session_id: 7,
        };
        let mut packet = Vec::new();
        encode_udp_response(&USER_PSK, &target, &control, b"", &mut packet).unwrap();
        let (decoded, payload) = decode_udp_response(&client(), &mut packet).unwrap();
        assert_eq!(decoded, target);
        assert!(payload.is_empty());
    }

    #[test]
    fn udp_response_control_echoes_the_request_session() {
        let target = domain();
        let mut request_packet = encode_udp_request(&client(), &target, b"ping").unwrap();
        let request = decode_udp_request(&server(), &cache(), &mut request_packet).unwrap();
        let control = UdpResponseControl {
            server_session_id: 42,
            packet_id: 1,
            client_session_id: request.client_session_id,
        };
        let mut response = Vec::new();
        encode_udp_response(&USER_PSK, &target, &control, b"pong", &mut response).unwrap();
        let (decoded_target, payload, decoded_control) =
            decode_udp_response_with_control(&client(), &mut response).unwrap();
        assert_eq!(decoded_target, target);
        assert_eq!(payload, b"pong");
        assert_eq!(decoded_control, control);
        assert_eq!(decoded_control.client_session_id, request.client_session_id);
    }

    #[test]
    fn udp_replayed_request_is_rejected() {
        let original = encode_udp_request(&client(), &domain(), b"hello").unwrap();
        let cache = cache();
        let mut packet = original.clone();
        decode_udp_request(&server(), &cache, &mut packet).unwrap();
        let error = decode_udp_request(&server(), &cache, &mut original.clone()).unwrap_err();
        assert!(matches!(error, Ss2022Error::ReplayDetected), "{error:?}");
        assert_eq!(cache.duplicates(), 1);
    }

    #[test]
    fn udp_malformed_packets_fail_closed() {
        let good = encode_udp_request(&client(), &domain(), b"hello").unwrap();
        let mut truncated = good.clone();
        truncated.pop();
        let cases = vec![
            vec![0u8; 8],
            truncated,
            raw_request(2, 0, &[0x09, 0, 0, 0, 0, 0, 0, 0], 0, 0),
            raw_request(3, 0, &[0x01, 127, 0, 0, 1, 0, 80], 0, 5000),
        ];
        for mut packet in cases {
            assert!(decode_udp_request(&server(), &cache(), &mut packet).is_err());
        }
    }

    fn raw_request(
        session_id: u64,
        packet_id: u64,
        address: &[u8],
        padding: usize,
        declared_padding: u16,
    ) -> Vec<u8> {
        let mut session_block = [0u8; BLOCK_LEN];
        session_block[..8].copy_from_slice(&session_id.to_be_bytes());
        session_block[8..].copy_from_slice(&packet_id.to_be_bytes());
        let identity = eih::encrypt_udp(&SERVER_PSK, &USER_PSK, &session_block).expect("EIH");
        let mut header = session_block.to_vec();
        header.extend_from_slice(&identity);
        header.push(CLIENT_SOCKET_TYPE);
        header.extend_from_slice(&random::now_secs().to_be_bytes());
        header.extend_from_slice(&declared_padding.to_be_bytes());
        header.resize(header.len() + padding, 0);
        header.extend_from_slice(address);
        header.extend_from_slice(b"x");
        header.resize(header.len() + TAG_LEN, 0);
        let cipher = UdpCipher::new(METHOD, &USER_PSK, session_id);
        let nonce = nonce_from(&session_block);
        cipher.encrypt_packet(&nonce, &mut header[BLOCK_LEN + EIH_LEN..]);
        ecb_encrypt(&SERVER_PSK, &mut header[..BLOCK_LEN]).expect("ECB");
        header
    }
}
