//! Salt, session identifier and padding randomness.

use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};

use super::{MAX_PADDING_SIZE, SALT_LEN, Ss2022Error};

pub(crate) fn fill(out: &mut [u8]) -> Result<(), Ss2022Error> {
    SystemRandom::new()
        .fill(out)
        .map_err(|_| Ss2022Error::Random)
}

pub(crate) fn random_salt() -> Result<[u8; SALT_LEN], Ss2022Error> {
    let mut salt = [0u8; SALT_LEN];
    fill(&mut salt)?;
    Ok(salt)
}

/// Random 64-bit session or packet identifier.
pub fn random_u64() -> Result<u64, Ss2022Error> {
    let mut bytes = [0u8; 8];
    fill(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

/// Reference padding formula: random padding only for an empty payload.
pub(crate) fn padding_size(payload_len: usize) -> Result<usize, Ss2022Error> {
    if payload_len != 0 {
        return Ok(0);
    }
    random_padding()
}

/// Non-zero random padding for a handshake chunk that carries no payload.
/// Reference servers reject a zero-padding header-only first chunk.
pub(crate) fn handshake_padding() -> Result<usize, Ss2022Error> {
    let mut bytes = [0u8; 2];
    fill(&mut bytes)?;
    Ok(1 + u16::from_be_bytes(bytes) as usize % MAX_PADDING_SIZE)
}

fn random_padding() -> Result<usize, Ss2022Error> {
    let mut bytes = [0u8; 2];
    fill(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes) as usize % (MAX_PADDING_SIZE + 1))
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(crate) fn timestamp_valid(timestamp: u64, now: u64) -> bool {
    now.abs_diff(timestamp) <= super::SERVER_STREAM_TIMESTAMP_MAX_DIFF
}
