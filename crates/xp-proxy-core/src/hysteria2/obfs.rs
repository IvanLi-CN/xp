//! Hysteria2 Salamander obfuscation.
//!
//! Each QUIC packet becomes `salt || (packet XOR BLAKE2b-256(key || salt))`, where
//! `key = BLAKE2b-256(password)` and `salt` is 8 random bytes.

use blake2::{
    Blake2bVar,
    digest::{Update, VariableOutput},
};
use ring::rand::{SecureRandom, SystemRandom};

use super::Hysteria2Error;

const SALT_LEN: usize = 8;
const KEY_LEN: usize = 32;

/// One Salamander key.
pub struct Salamander {
    key: [u8; KEY_LEN],
}

impl Salamander {
    pub fn new(password: &str) -> Self {
        Self {
            key: blake2b_256(password.as_bytes()),
        }
    }

    /// Seals one packet with a fresh random salt.
    pub fn seal(&self, packet: &[u8]) -> Result<Vec<u8>, Hysteria2Error> {
        let mut salt = [0u8; SALT_LEN];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| Hysteria2Error::Random)?;
        Ok(self.seal_with_salt(packet, salt))
    }

    /// Seals one packet with a caller-supplied salt, for tests and replay fixtures.
    pub fn seal_with_salt(&self, packet: &[u8], salt: [u8; SALT_LEN]) -> Vec<u8> {
        let mask = self.mask(&salt);
        let mut out = Vec::with_capacity(SALT_LEN + packet.len());
        out.extend_from_slice(&salt);
        out.extend(packet.iter().zip(mask.iter()).map(|(byte, key)| byte ^ key));
        out
    }

    /// Opens one sealed packet and strips its salt.
    pub fn open(&self, packet: &[u8]) -> Result<Vec<u8>, Hysteria2Error> {
        if packet.len() < SALT_LEN {
            return Err(Hysteria2Error::PacketTooShort);
        }
        let salt: [u8; SALT_LEN] = packet[..SALT_LEN].try_into().expect("length checked");
        let mask = self.mask(&salt);
        Ok(packet[SALT_LEN..]
            .iter()
            .zip(mask.iter())
            .map(|(byte, key)| byte ^ key)
            .collect())
    }

    fn mask(&self, salt: &[u8; SALT_LEN]) -> [u8; KEY_LEN] {
        let mut input = [0u8; KEY_LEN + SALT_LEN];
        input[..KEY_LEN].copy_from_slice(&self.key);
        input[KEY_LEN..].copy_from_slice(salt);
        blake2b_256(&input)
    }
}

fn blake2b_256(input: &[u8]) -> [u8; KEY_LEN] {
    let mut hasher = Blake2bVar::new(KEY_LEN).expect("32-byte BLAKE2b is valid");
    hasher.update(input);
    let mut out = [0u8; KEY_LEN];
    hasher
        .finalize_variable(&mut out)
        .expect("output length matches");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_with_a_fixed_salt() {
        let obfs = Salamander::new("secret");
        let sealed = obfs.seal_with_salt(b"hello", [1; 8]);
        assert_eq!(obfs.open(&sealed).expect("open"), b"hello");
    }

    #[test]
    fn wrong_password_does_not_recover_the_plaintext() {
        let sealed = Salamander::new("secret").seal_with_salt(b"hello", [1; 8]);
        let opened = Salamander::new("other").open(&sealed).expect("open");
        assert_ne!(opened, b"hello");
    }

    #[test]
    fn different_salts_produce_different_wire_bytes() {
        let obfs = Salamander::new("secret");
        assert_ne!(
            obfs.seal_with_salt(b"hello", [1; 8]),
            obfs.seal_with_salt(b"hello", [2; 8])
        );
    }

    #[test]
    fn random_salt_round_trips() {
        let obfs = Salamander::new("secret");
        let sealed = obfs.seal(b"hello").expect("seal");
        assert_eq!(obfs.open(&sealed).expect("open"), b"hello");
    }

    #[test]
    fn rejects_a_packet_shorter_than_the_salt() {
        assert!(matches!(
            Salamander::new("secret").open(&[0; 7]),
            Err(Hysteria2Error::PacketTooShort)
        ));
    }
}
