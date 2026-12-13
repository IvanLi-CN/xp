//! Linux `/dev/net/tun` backed `PacketIo` (ADR 0046).
//!
//! `libc` exports `TUNSETIFF` but not `ifreq` on glibc/musl Linux, so the layout
//! is declared here with a compile-time size assertion.

use super::PacketIo;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::unix::AsyncFd;

const IFNAMSIZ: usize = 16;
const IFF_UP: i16 = 0x0001;
const IFF_TUN: i16 = 0x0001;
const IFF_NO_PI: i16 = 0x1000;

#[repr(C)]
#[derive(Clone, Copy)]
struct IfReq {
    name: [u8; IFNAMSIZ],
    data: [u8; 24],
}

const _: () = assert!(std::mem::size_of::<IfReq>() == 40);

impl IfReq {
    fn new(name: &str) -> io::Result<Self> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() >= IFNAMSIZ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid interface name",
            ));
        }
        let mut name_buf = [0u8; IFNAMSIZ];
        name_buf[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            name: name_buf,
            data: [0u8; 24],
        })
    }

    fn set_short(&mut self, value: i16) {
        self.data[..2].copy_from_slice(&value.to_ne_bytes());
    }

    fn short(&self) -> i16 {
        i16::from_ne_bytes(self.data[..2].try_into().expect("short"))
    }

    fn set_int(&mut self, value: i32) {
        self.data[..4].copy_from_slice(&value.to_ne_bytes());
    }

    fn int(&self) -> i32 {
        i32::from_ne_bytes(self.data[..4].try_into().expect("int"))
    }
}

fn ioctl_ifreq(fd: RawFd, request: u64, req: &mut IfReq) -> io::Result<()> {
    // SAFETY: `req` is a valid, writable `ifreq` for the duration of the call.
    let rc = unsafe { libc::ioctl(fd, request as _, req as *mut IfReq) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A TUN device carrying bare IP datagrams.
pub struct TunDevice {
    fd: AsyncFd<OwnedFd>,
    name: String,
    mtu: usize,
}

impl TunDevice {
    /// Attaches to `name`, creating it when absent, then applies `mtu` and brings it up.
    pub fn open(name: &str, mtu: usize) -> io::Result<Self> {
        // SAFETY: the path is a NUL-terminated literal; the fd is checked below.
        let raw = unsafe {
            libc::open(
                c"/dev/net/tun".as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is an owned fd returned by `open` above.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let device = Self {
            fd: AsyncFd::new(owned)?,
            name: name.to_owned(),
            mtu,
        };
        device.attach()?;
        device.set_mtu(mtu)?;
        device.bring_up()?;
        Ok(device)
    }

    fn attach(&self) -> io::Result<()> {
        let mut req = IfReq::new(&self.name)?;
        req.set_short(IFF_TUN | IFF_NO_PI);
        ioctl_ifreq(self.fd.as_raw_fd(), libc::TUNSETIFF as u64, &mut req)
    }

    /// Runs `request` against a throwaway datagram socket, as `SIOC*` ioctls require.
    fn with_control_socket<T>(&self, f: impl FnOnce(RawFd) -> io::Result<T>) -> io::Result<T> {
        // SAFETY: plain socket creation; the fd is closed by `OwnedFd`.
        let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is an owned fd returned by `socket` above.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        f(owned.as_raw_fd())
    }

    fn set_mtu(&self, mtu: usize) -> io::Result<()> {
        let mtu = i32::try_from(mtu)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mtu out of range"))?;
        let mut req = IfReq::new(&self.name)?;
        req.set_int(mtu);
        self.with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFMTU as u64, &mut req))
    }

    fn bring_up(&self) -> io::Result<()> {
        let mut req = IfReq::new(&self.name)?;
        self.with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCGIFFLAGS as u64, &mut req))?;
        let flags = req.short() | IFF_UP;
        req.set_short(flags);
        self.with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFFLAGS as u64, &mut req))
    }

    /// Assigns an IPv4 address and prefix length to the interface.
    pub fn set_ipv4(&self, addr: std::net::Ipv4Addr, prefix_len: u8) -> io::Result<()> {
        let mut req = IfReq::new(&self.name)?;
        // `struct sockaddr_in` is 16 bytes and fits the union.
        let mut sockaddr = [0u8; 16];
        sockaddr[..2].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
        sockaddr[2..4].copy_from_slice(&0u16.to_be_bytes());
        sockaddr[4..8].copy_from_slice(&addr.octets());
        req.data[..16].copy_from_slice(&sockaddr);
        self.with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFADDR as u64, &mut req))?;

        let mask = if prefix_len == 0 {
            0u32
        } else {
            u32::MAX << (32 - u32::from(prefix_len))
        };
        let mut req = IfReq::new(&self.name)?;
        let mut sockaddr = [0u8; 16];
        sockaddr[..2].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
        sockaddr[4..8].copy_from_slice(&mask.to_be_bytes());
        req.data[..16].copy_from_slice(&sockaddr);
        self.with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFNETMASK as u64, &mut req))
    }

    /// Interface name as configured.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Maximum transmission unit applied at open time.
    pub fn mtu(&self) -> usize {
        self.mtu
    }
}

fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is a valid writable slice of the given length.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

fn write_fd(fd: RawFd, packet: &[u8]) -> io::Result<()> {
    // SAFETY: `packet` is a valid readable slice of the given length.
    let n = unsafe { libc::write(fd, packet.as_ptr().cast(), packet.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != packet.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short write on tun device",
        ));
    }
    Ok(())
}

impl PacketIo for TunDevice {
    async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.fd.readable().await?;
            match guard.try_io(|inner| read_fd(inner.get_ref().as_raw_fd(), buf)) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        loop {
            let mut guard = self.fd.writable().await?;
            match guard.try_io(|inner| write_fd(inner.get_ref().as_raw_fd(), packet)) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ifreq_layout_matches_kernel() {
        assert_eq!(std::mem::size_of::<IfReq>(), 40);
    }

    #[test]
    fn interface_name_is_nul_padded() {
        let req = IfReq::new("xp0").expect("valid name");
        assert_eq!(&req.name[..4], b"xp0\0");
    }

    #[test]
    fn interface_name_rejects_overlong() {
        let long = "abcdefghijklmnop";
        assert!(IfReq::new(long).is_err());
    }
}
