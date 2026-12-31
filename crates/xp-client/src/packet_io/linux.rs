//! Linux `/dev/net/tun` backed `PacketIo` (ADR 0046).
//!
//! `libc` exports `TUNSETIFF` but not `ifreq` on glibc/musl Linux, so the layout is
//! declared here. The kernel's `struct ifreq` is 40 bytes on 64-bit and 32 bytes on
//! 32-bit targets; this declaration is the larger of the two and only fills the first
//! 8 bytes of the union, so passing it to the four ioctls below is safe on either word
//! size. That is the invariant; a size comparison against a literal could never fail.

use super::PacketIo;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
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
}
// `libc::Ioctl` is `c_ulong` on glibc and `c_int` on musl, so the request type has to
// follow the target libc instead of being spelled here.
fn ioctl_ifreq(fd: RawFd, request: libc::Ioctl, req: &mut IfReq) -> io::Result<()> {
    // SAFETY: `req` is a valid, writable `ifreq` for the duration of the call.
    let rc = unsafe { libc::ioctl(fd, request, req as *mut IfReq) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn attach(fd: RawFd, name: &str) -> io::Result<()> {
    let mut req = IfReq::new(name)?;
    req.set_short(IFF_TUN | IFF_NO_PI);
    ioctl_ifreq(fd, libc::TUNSETIFF as libc::Ioctl, &mut req)
}

/// Runs `request` against a throwaway datagram socket, as `SIOC*` ioctls require.
fn with_control_socket<T>(f: impl FnOnce(RawFd) -> io::Result<T>) -> io::Result<T> {
    // SAFETY: plain socket creation; the fd is closed by `OwnedFd`.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is an owned fd returned by `socket` above.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    f(owned.as_raw_fd())
}

fn set_mtu(name: &str, mtu: usize) -> io::Result<()> {
    let mtu = i32::try_from(mtu)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mtu out of range"))?;
    let mut req = IfReq::new(name)?;
    req.set_int(mtu);
    with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFMTU as libc::Ioctl, &mut req))
}

fn bring_up(name: &str) -> io::Result<()> {
    let mut req = IfReq::new(name)?;
    with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCGIFFLAGS as libc::Ioctl, &mut req))?;
    let flags = req.short() | IFF_UP;
    req.set_short(flags);
    with_control_socket(|fd| ioctl_ifreq(fd, libc::SIOCSIFFLAGS as libc::Ioctl, &mut req))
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
        Self::from_fd(create(name, mtu)?, name, mtu)
    }

    /// Wraps a device the caller already created with [`create`].
    ///
    /// The daemon creates the TUN while it still holds `CAP_NET_ADMIN` and hands the fd to a
    /// core that runs unprivileged (ADR 0052). The fd must come from [`create`]: registering
    /// with epoll after the attach is what arms the wait queue for packet arrival.
    pub fn from_fd(fd: OwnedFd, name: &str, mtu: usize) -> io::Result<Self> {
        Ok(Self {
            fd: AsyncFd::new(fd)?,
            name: name.to_owned(),
            mtu,
        })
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

/// Creates the device and returns its fd, leaving `O_CLOEXEC` set.
///
/// Requires `CAP_NET_ADMIN`. The caller owns the fd and decides who inherits it, which is
/// what lets the data plane run without that capability (ADR 0052).
pub fn create(name: &str, mtu: usize) -> io::Result<OwnedFd> {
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
    let raw = owned.as_raw_fd();
    attach(raw, name)?;
    set_mtu(name, mtu)?;
    bring_up(name)?;
    Ok(owned)
}

/// Configures per-interface IPv4/IPv6 virtual addresses on a Virtual LAN TUN (`xpvN`).
///
/// Uses BusyBox-compatible `ip addr flush` + `ip addr add` instead of `ip addr replace`.
pub fn configure_addresses(
    name: &str,
    v4: Option<(Ipv4Addr, u8)>,
    v6: Option<(Ipv6Addr, u8)>,
) -> io::Result<()> {
    let _ = IfReq::new(name)?;
    let _ = Command::new("ip")
        .args(["-4", "addr", "flush", "dev", name, "scope", "global"])
        .status();
    if let Some((ip, prefix)) = v4 {
        let cidr = format!("{ip}/{prefix}");
        run_ip(&["-4", "addr", "add", &cidr, "dev", name])?;
    }
    let _ = Command::new("ip")
        .args(["-6", "addr", "flush", "dev", name, "scope", "global"])
        .status();
    if let Some((ip, prefix)) = v6 {
        let _ = std::fs::write(format!("/proc/sys/net/ipv6/conf/{name}/disable_ipv6"), "0");
        let cidr = format!("{ip}/{prefix}");
        run_ip(&["-6", "addr", "add", &cidr, "dev", name])?;
    }
    let _ = std::fs::write(format!("/proc/sys/net/ipv4/conf/{name}/rp_filter"), "0");
    Ok(())
}

/// Creates a TUN device, sets MTU, brings it up, and assigns its Virtual LAN addresses.
pub fn create_with_addresses(
    name: &str,
    mtu: usize,
    v4: Option<(Ipv4Addr, u8)>,
    v6: Option<(Ipv6Addr, u8)>,
) -> io::Result<OwnedFd> {
    let owned = create(name, mtu)?;
    configure_addresses(name, v4, v6)?;
    Ok(owned)
}

fn run_ip(args: &[&str]) -> io::Result<()> {
    let status = Command::new("ip").args(args).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "ip {} exited with {status}",
            args.join(" ")
        )));
    }
    Ok(())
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
        let mtu = self.mtu;
        if buf.len() < mtu {
            // A TUN read takes one packet and silently discards what does not fit, so a
            // short buffer would return a truncated datagram as if it were whole.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "buffer smaller than the interface MTU",
            ));
        }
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
