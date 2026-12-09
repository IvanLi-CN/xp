//! Hysteria2 Salamander obfuscation.
//!
//! Each QUIC packet becomes `salt || (packet XOR BLAKE2b-256(password || salt))`,
//! where `salt` is 8 random bytes.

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
    psk: Vec<u8>,
}

impl Salamander {
    pub fn new(password: &str) -> Self {
        Self {
            psk: password.as_bytes().to_vec(),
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
        out.extend(
            packet
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % KEY_LEN]),
        );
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
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % KEY_LEN])
            .collect())
    }

    fn mask(&self, salt: &[u8; SALT_LEN]) -> [u8; KEY_LEN] {
        let mut input = Vec::with_capacity(self.psk.len() + SALT_LEN);
        input.extend_from_slice(&self.psk);
        input.extend_from_slice(salt);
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

/// QUIC datagram socket that applies Salamander to every UDP packet.
///
/// Hysteria2 obfuscates the QUIC packets themselves, so this wraps the endpoint
/// socket rather than the application datagrams.
pub struct ObfsUdpSocket {
    inner: tokio::net::UdpSocket,
    obfs: Salamander,
    receive: std::sync::Mutex<Vec<u8>>,
}

impl std::fmt::Debug for ObfsUdpSocket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObfsUdpSocket")
            .finish_non_exhaustive()
    }
}

impl ObfsUdpSocket {
    pub fn new(inner: tokio::net::UdpSocket, password: &str) -> Self {
        Self {
            inner,
            obfs: Salamander::new(password),
            receive: std::sync::Mutex::new(vec![0u8; 65_535]),
        }
    }
}

impl quinn::AsyncUdpSocket for ObfsUdpSocket {
    fn create_io_poller(self: std::sync::Arc<Self>) -> std::pin::Pin<Box<dyn quinn::UdpPoller>> {
        Box::pin(ObfsPoller { socket: self })
    }

    fn try_send(&self, transmit: &quinn::udp::Transmit<'_>) -> std::io::Result<()> {
        let sealed = self
            .obfs
            .seal(transmit.contents)
            .map_err(std::io::Error::other)?;
        let sent = self.inner.try_send_to(&sealed, transmit.destination)?;
        if sent == sealed.len() {
            Ok(())
        } else {
            Err(std::io::Error::other("short Salamander UDP send"))
        }
    }

    fn poll_recv(
        &self,
        cx: &mut std::task::Context,
        bufs: &mut [std::io::IoSliceMut<'_>],
        meta: &mut [quinn::udp::RecvMeta],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let Some(target) = bufs.first_mut() else {
            return std::task::Poll::Ready(Ok(0));
        };
        if meta.is_empty() {
            return std::task::Poll::Ready(Ok(0));
        }
        let mut buffer = self
            .receive
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            let mut read = tokio::io::ReadBuf::new(&mut buffer);
            match self.inner.poll_recv_from(cx, &mut read) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(Err(error)) => return std::task::Poll::Ready(Err(error)),
                std::task::Poll::Ready(Ok(address)) => {
                    let Ok(packet) = self.obfs.open(read.filled()) else {
                        continue;
                    };
                    if packet.len() > target.len() {
                        return std::task::Poll::Ready(Err(std::io::Error::other(
                            "Salamander packet exceeds the receive buffer",
                        )));
                    }
                    target[..packet.len()].copy_from_slice(&packet);
                    meta[0] = quinn::udp::RecvMeta {
                        addr: address,
                        len: packet.len(),
                        stride: packet.len(),
                        ecn: None,
                        dst_ip: None,
                    };
                    return std::task::Poll::Ready(Ok(1));
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

struct ObfsPoller {
    socket: std::sync::Arc<ObfsUdpSocket>,
}

impl std::fmt::Debug for ObfsPoller {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ObfsPoller").finish_non_exhaustive()
    }
}

impl quinn::UdpPoller for ObfsPoller {
    fn poll_writable(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.socket.inner.poll_send_ready(cx)
    }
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
    fn round_trips_a_packet_larger_than_the_mask() {
        let obfs = Salamander::new("secret");
        let payload = vec![0x5au8; 1258];
        let sealed = obfs.seal_with_salt(&payload, [7; 8]);
        assert_eq!(sealed.len(), payload.len() + 8);
        assert_eq!(obfs.open(&sealed).expect("open"), payload);
    }

    #[test]
    fn rejects_a_packet_shorter_than_the_salt() {
        assert!(matches!(
            Salamander::new("secret").open(&[0; 7]),
            Err(Hysteria2Error::PacketTooShort)
        ));
    }
}
