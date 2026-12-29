//! Packet seam between the TUN device and the userspace stack (ADR 0046).

use std::future::Future;
use std::io;

/// Whole-IP-datagram seam. Implementations carry bare IP packets: no TUN
/// prefix and no Ethernet header.
pub trait PacketIo {
    /// Reads one IP packet into `buf`, returning its length.
    ///
    /// `buf` must hold at least one full datagram (the interface MTU): a shorter buffer
    /// cannot receive one packet without losing its tail.
    fn read_packet(&mut self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;

    /// Writes one IP packet. The slice must be exactly one datagram.
    fn write_packet(&mut self, packet: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
}

#[cfg(target_os = "linux")]
pub mod linux;

/// In-memory pair used by tests and by the control-plane harness.
pub mod memory {
    use super::PacketIo;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    struct Shared {
        queue: Mutex<VecDeque<Vec<u8>>>,
        notify: Notify,
    }

    /// One direction of a memory pipe.
    pub struct End {
        inbound: Arc<Shared>,
        outbound: Arc<Shared>,
    }

    /// Creates two connected ends. Packets written to one are read from the other.
    pub fn pair() -> (End, End) {
        let a = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
        });
        let b = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
        });
        (
            End {
                inbound: a.clone(),
                outbound: b.clone(),
            },
            End {
                inbound: b,
                outbound: a,
            },
        )
    }

    impl End {
        /// Pushes a packet that the peer will read, as if the network sent it.
        pub fn inject(&self, packet: &[u8]) {
            self.outbound
                .queue
                .lock()
                .expect("queue lock")
                .push_back(packet.to_vec());
            self.outbound.notify.notify_waiters();
        }

        /// Takes every packet the peer has written to this end.
        pub fn drain(&self) -> Vec<Vec<u8>> {
            self.inbound
                .queue
                .lock()
                .expect("queue lock")
                .drain(..)
                .collect()
        }
    }

    impl PacketIo for End {
        async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                // Arm the waiter before looking at the queue: `notify_waiters` stores no
                // permit, so a push landing between the check and `await` would be lost.
                let notified = self.inbound.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let packet = {
                    let mut queue = self.inbound.queue.lock().expect("queue lock");
                    queue.pop_front()
                };
                if let Some(packet) = packet {
                    if packet.len() > buf.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "packet larger than buffer",
                        ));
                    }
                    buf[..packet.len()].copy_from_slice(&packet);
                    return Ok(packet.len());
                }
                notified.await;
            }
        }

        async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
            self.outbound
                .queue
                .lock()
                .expect("queue lock")
                .push_back(packet.to_vec());
            self.outbound.notify.notify_waiters();
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn packets_cross_in_both_directions() {
            let (mut a, mut b) = pair();
            let mut buf = [0u8; 64];

            a.write_packet(&[1, 2, 3]).await.expect("write");
            let n = b.read_packet(&mut buf).await.expect("read");
            assert_eq!(&buf[..n], &[1, 2, 3]);

            b.write_packet(&[9]).await.expect("write");
            let n = a.read_packet(&mut buf).await.expect("read");
            assert_eq!(&buf[..n], &[9]);
        }

        #[tokio::test]
        async fn oversize_packet_is_rejected() {
            let (a, mut b) = pair();
            a.inject(&[0u8; 8]);
            let mut small = [0u8; 4];
            let error = b.read_packet(&mut small).await.expect_err("must reject");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        }
    }
}
