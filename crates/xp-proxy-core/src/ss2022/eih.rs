//! Extensible Identity Header (EIH) encoding and decoding.
//!
//! TCP derives an identity subkey from `iPSK || salt` and AES-ECB-encrypts the
//! BLAKE3 hash prefix of the user PSK. UDP uses the endpoint PSK directly and XORs
//! the plaintext session identifier block into the same hash prefix before
//! encryption, mirroring the reference implementation.

use aes::{
    Aes128, Block,
    cipher::{BlockDecrypt, BlockEncrypt, KeyInit},
};

use super::{EIH_LEN, PSK_LEN, Ss2022Error};

const EIH_SUBKEY_CONTEXT: &str = "shadowsocks 2022 identity subkey";

fn blake3_prefix(psk: &[u8; PSK_LEN]) -> [u8; EIH_LEN] {
    let hash = blake3::hash(psk);
    let mut out = [0u8; EIH_LEN];
    out.copy_from_slice(&hash.as_bytes()[..EIH_LEN]);
    out
}

fn identity_subkey(server_psk: &[u8; PSK_LEN], salt: &[u8; 16]) -> [u8; 32] {
    let mut material = [0u8; PSK_LEN + 16];
    material[..PSK_LEN].copy_from_slice(server_psk);
    material[PSK_LEN..].copy_from_slice(salt);
    blake3::derive_key(EIH_SUBKEY_CONTEXT, &material)
}

fn aes128(key: &[u8]) -> Result<Aes128, Ss2022Error> {
    Aes128::new_from_slice(key).map_err(|_| Ss2022Error::InvalidMethod)
}

/// Client-side TCP EIH for `user_psk`, keyed by the endpoint PSK and stream salt.
pub(crate) fn encrypt_tcp(
    server_psk: &[u8; PSK_LEN],
    salt: &[u8; 16],
    user_psk: &[u8; PSK_LEN],
) -> Result<[u8; EIH_LEN], Ss2022Error> {
    let subkey = identity_subkey(server_psk, salt);
    let mut block = Block::from(blake3_prefix(user_psk));
    aes128(&subkey[..16])?.encrypt_block(&mut block);
    let mut out = [0u8; EIH_LEN];
    out.copy_from_slice(block.as_slice());
    Ok(out)
}

/// Server-side TCP EIH lookup hash.
pub(crate) fn decrypt_tcp(
    server_psk: &[u8; PSK_LEN],
    salt: &[u8; 16],
    eih: &[u8; EIH_LEN],
) -> Result<[u8; EIH_LEN], Ss2022Error> {
    let subkey = identity_subkey(server_psk, salt);
    let mut block = Block::from(*eih);
    aes128(&subkey[..16])?.decrypt_block(&mut block);
    let mut out = [0u8; EIH_LEN];
    out.copy_from_slice(block.as_slice());
    Ok(out)
}

/// Client-side UDP EIH bound to the plaintext session identifier block.
pub(crate) fn encrypt_udp(
    server_psk: &[u8; PSK_LEN],
    user_psk: &[u8; PSK_LEN],
    session_block: &[u8; 16],
) -> Result<[u8; EIH_LEN], Ss2022Error> {
    let mut hash = blake3_prefix(user_psk);
    for (byte, mask) in hash.iter_mut().zip(session_block) {
        *byte ^= mask;
    }
    let mut block = Block::from(hash);
    aes128(server_psk)?.encrypt_block(&mut block);
    let mut out = [0u8; EIH_LEN];
    out.copy_from_slice(block.as_slice());
    Ok(out)
}

/// Server-side UDP EIH lookup hash, unbound from the session identifier block.
pub(crate) fn decrypt_udp(
    server_psk: &[u8; PSK_LEN],
    eih: &[u8; EIH_LEN],
    session_block: &[u8; 16],
) -> Result<[u8; EIH_LEN], Ss2022Error> {
    let mut block = Block::from(*eih);
    aes128(server_psk)?.decrypt_block(&mut block);
    let mut out = [0u8; EIH_LEN];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = block.as_slice()[index] ^ session_block[index];
    }
    Ok(out)
}
