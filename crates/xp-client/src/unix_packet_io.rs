//! Unix fd and macOS `utun` implementations of [`PacketIo`] (ADR 0046, ADR 0057).

use crate::packet_io::PacketIo;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;

/// BSD `AF_INET` protocol family tag in big-endian `utun` 4-byte header.
const UTUN_AF_INET: [u8; 4] = [0, 0, 0, 2];
/// BSD `AF_INET6` protocol family tag in big-endian `utun` 4-byte header.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
const UTUN_AF_INET6: [u8; 4] = [0, 0, 0, 30];
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
const UTUN_AF_INET6: [u8; 4] = [0, 0, 0, 10];

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let raw = fd.as_raw_fd();
    // Safety: `fcntl` operates on a valid owned file descriptor.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK != 0 {
        return Ok(());
    }
    // Safety: preserves existing descriptor flags while enabling non-blocking I/O.
    let rc = unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bare IP packet seam over a Unix descriptor such as Android `VpnService` `tunFd`.
pub struct UnixFdPacketIo {
    inner: AsyncFd<OwnedFd>,
}

impl UnixFdPacketIo {
    /// Wraps `fd`, marks it non-blocking, and registers it with the active Tokio reactor.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        set_nonblocking(&fd)?;
        Ok(Self {
            inner: AsyncFd::new(fd)?,
        })
    }

    pub fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.inner.as_raw_fd()
    }
}

impl PacketIo for UnixFdPacketIo {
    async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.inner.readable().await?;
            match guard.try_io(|inner| {
                let raw = inner.get_ref().as_raw_fd();
                // Safety: `buf` is valid writable memory of length `buf.len()`.
                let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        if packet.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot write empty IP packet",
            ));
        }
        loop {
            let mut guard = self.inner.writable().await?;
            match guard.try_io(|inner| {
                let raw = inner.get_ref().as_raw_fd();
                // Safety: `packet` is valid readable memory of length `packet.len()`.
                let n = unsafe { libc::write(raw, packet.as_ptr().cast(), packet.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else if (n as usize) != packet.len() {
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to TUN descriptor",
                    ))
                } else {
                    Ok(())
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }
}

/// macOS `utun` packet seam keeping 4-byte protocol-family framing inside the main process.
pub struct UtunPacketIo {
    inner: AsyncFd<OwnedFd>,
    scratch: Vec<u8>,
}

impl UtunPacketIo {
    /// Wraps a `utun` descriptor received from the privileged helper via `SCM_RIGHTS`.
    pub fn new(fd: OwnedFd, mtu: usize) -> io::Result<Self> {
        set_nonblocking(&fd)?;
        Ok(Self {
            inner: AsyncFd::new(fd)?,
            scratch: vec![0u8; mtu.max(1500).saturating_add(4)],
        })
    }

    pub fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.inner.as_raw_fd()
    }
}

impl PacketIo for UtunPacketIo {
    async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let needed = buf.len().saturating_add(4);
        if self.scratch.len() < needed {
            self.scratch.resize(needed, 0);
        }
        loop {
            let mut guard = self.inner.readable().await?;
            let read_len = match guard.try_io(|inner| {
                let raw = inner.get_ref().as_raw_fd();
                // Safety: `scratch` holds at least `buf.len() + 4` writable bytes.
                let n = unsafe {
                    libc::read(raw, self.scratch.as_mut_ptr().cast(), self.scratch.len())
                };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(n)) => n,
                Ok(Err(err)) => return Err(err),
                Err(_would_block) => continue,
            };
            if read_len <= 4 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "utun frame shorter than 4-byte protocol-family header",
                ));
            }
            let header = &self.scratch[..4];
            if header != UTUN_AF_INET && header != UTUN_AF_INET6 {
                continue;
            }
            let payload_len = read_len - 4;
            if payload_len > buf.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "utun IP payload exceeds caller buffer",
                ));
            }
            buf[..payload_len].copy_from_slice(&self.scratch[4..read_len]);
            return Ok(payload_len);
        }
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        let header = match packet.first().map(|byte| byte >> 4) {
            Some(4) => UTUN_AF_INET,
            Some(6) => UTUN_AF_INET6,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "packet must start with IPv4 or IPv6 version nibble",
                ));
            }
        };
        let total = packet.len().saturating_add(4);
        if self.scratch.len() < total {
            self.scratch.resize(total, 0);
        }
        self.scratch[..4].copy_from_slice(&header);
        self.scratch[4..total].copy_from_slice(packet);
        loop {
            let mut guard = self.inner.writable().await?;
            match guard.try_io(|inner| {
                let raw = inner.get_ref().as_raw_fd();
                // Safety: `scratch[..total]` holds header + IP packet.
                let n = unsafe { libc::write(raw, self.scratch.as_ptr().cast(), total) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else if (n as usize) != total {
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to utun descriptor",
                    ))
                } else {
                    Ok(())
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    fn dgram_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        // Safety: creates a connected Unix datagram socket pair.
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair failed: {}", io::Error::last_os_error());
        // Safety: kernel returned two fresh, uniquely owned descriptors.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[tokio::test]
    async fn unix_fd_packet_io_transfers_bare_packets() {
        let (a, b) = dgram_pair();
        let mut tx = UnixFdPacketIo::new(a).expect("tx");
        let mut rx = UnixFdPacketIo::new(b).expect("rx");
        let pkt = [0x45u8, 0, 0, 20, 1, 2, 3, 4];
        tx.write_packet(&pkt).await.expect("write");
        let mut buf = [0u8; 64];
        let n = rx.read_packet(&mut buf).await.expect("read");
        assert_eq!(&buf[..n], &pkt);
    }

    #[tokio::test]
    async fn utun_packet_io_frames_ipv4_and_ipv6() {
        let (a, b) = dgram_pair();
        let mut utun = UtunPacketIo::new(a, 1500).expect("utun");
        let mut peer = UnixFdPacketIo::new(b).expect("peer");

        let v4 = [0x45u8, 0, 0, 20, 10, 0, 0, 1];
        utun.write_packet(&v4).await.expect("write v4");
        let mut wire = [0u8; 64];
        let n = peer.read_packet(&mut wire).await.expect("read wire v4");
        assert_eq!(&wire[..4], &UTUN_AF_INET);
        assert_eq!(&wire[4..n], &v4);

        let mut framed_v6 = Vec::from(UTUN_AF_INET6);
        let v6 = [0x60u8, 0, 0, 0, 0, 0, 0, 64];
        framed_v6.extend_from_slice(&v6);
        peer.write_packet(&framed_v6).await.expect("write v6");
        let mut out = [0u8; 64];
        let n = utun.read_packet(&mut out).await.expect("read v6");
        assert_eq!(&out[..n], &v6);
    }

    #[tokio::test]
    async fn utun_packet_io_rejects_non_ip_and_truncated_frames() {
        let (a, b) = dgram_pair();
        let mut utun = UtunPacketIo::new(a, 1500).expect("utun");
        let mut peer = UnixFdPacketIo::new(b).expect("peer");

        let bad = [0x10u8, 0, 0, 0];
        let err = utun.write_packet(&bad).await.expect_err("must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        peer.write_packet(&[0, 0, 0]).await.expect("short frame");
        let mut out = [0u8; 64];
        let err = utun.read_packet(&mut out).await.expect_err("must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
