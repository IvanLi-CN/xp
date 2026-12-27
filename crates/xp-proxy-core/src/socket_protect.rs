//! Cross-platform outbound socket protection to prevent TUN routing loops (ADR 0057).

use std::fmt;
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Protects an outbound socket descriptor before `connect` or packet transmission.
pub trait SocketProtector: Send + Sync + fmt::Debug {
    #[cfg(unix)]
    fn protect_fd(&self, fd: RawFd, is_ipv6: bool) -> io::Result<()>;

    #[cfg(not(unix))]
    fn protect_none(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Callback-backed protector for platform bridges such as Android `VpnService.protect(fd)`.
pub struct FnSocketProtector<F> {
    func: F,
}

impl<F> fmt::Debug for FnSocketProtector<F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("FnSocketProtector").finish()
    }
}

#[cfg(unix)]
impl<F> SocketProtector for FnSocketProtector<F>
where
    F: Fn(RawFd, bool) -> io::Result<()> + Send + Sync + 'static,
{
    fn protect_fd(&self, fd: RawFd, is_ipv6: bool) -> io::Result<()> {
        (self.func)(fd, is_ipv6)
    }
}

#[cfg(not(unix))]
impl<F> SocketProtector for FnSocketProtector<F> where F: Send + Sync + 'static {}

/// Wraps a closure as a [`SocketProtector`].
#[cfg(unix)]
pub fn socket_protector_fn<F>(func: F) -> Arc<dyn SocketProtector>
where
    F: Fn(RawFd, bool) -> io::Result<()> + Send + Sync + 'static,
{
    Arc::new(FnSocketProtector { func })
}

/// Validates an OS network interface name accepted by `SO_BINDTODEVICE` / `if_nametoindex`.
pub fn validate_interface_name(iface: &str) -> io::Result<()> {
    if iface.is_empty()
        || iface.len() >= 16
        || iface.contains(['/', ' ', '\t', '\0'])
        || iface == "."
        || iface == ".."
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid interface name '{iface}'"),
        ));
    }
    Ok(())
}

/// Binds outbound sockets to a named physical interface (`SO_BINDTODEVICE` / `IP_BOUND_IF`).
#[derive(Debug, Clone)]
pub struct InterfaceSocketProtector {
    iface: String,
}

impl InterfaceSocketProtector {
    pub fn new(iface: impl Into<String>) -> io::Result<Self> {
        let iface = iface.into();
        validate_interface_name(&iface)?;
        Ok(Self { iface })
    }

    pub fn interface(&self) -> &str {
        &self.iface
    }
}

impl SocketProtector for InterfaceSocketProtector {
    #[cfg(unix)]
    fn protect_fd(&self, fd: RawFd, is_ipv6: bool) -> io::Result<()> {
        protect_with_interface_name(fd, &self.iface, is_ipv6)
    }
}

/// Binds outbound sockets to an updatable macOS/BSD interface index (fail-closed at index 0).
#[derive(Debug)]
pub struct IfIndexSocketProtector {
    index: AtomicU32,
}

impl IfIndexSocketProtector {
    pub fn new(index: u32) -> Self {
        Self {
            index: AtomicU32::new(index),
        }
    }

    pub fn interface_index(&self) -> u32 {
        self.index.load(Ordering::Acquire)
    }

    pub fn set_interface_index(&self, index: u32) {
        self.index.store(index, Ordering::Release);
    }
}

impl SocketProtector for IfIndexSocketProtector {
    #[cfg(unix)]
    fn protect_fd(&self, fd: RawFd, is_ipv6: bool) -> io::Result<()> {
        let index = self.interface_index();
        if index == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "outbound interface index is unavailable",
            ));
        }
        protect_with_interface_index(fd, index, is_ipv6)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn protect_with_interface_name(fd: RawFd, iface: &str, _is_ipv6: bool) -> io::Result<()> {
    validate_interface_name(iface)?;
    let name = iface.as_bytes();
    // SAFETY: `name` is valid for `name.len()` bytes and `fd` is owned by the caller.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            name.as_ptr().cast(),
            name.len() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn protect_with_interface_name(fd: RawFd, iface: &str, is_ipv6: bool) -> io::Result<()> {
    use std::ffi::CString;
    validate_interface_name(iface)?;
    let name = CString::new(iface)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interface name contains NUL"))?;
    // SAFETY: `name` is a valid NUL-terminated C string.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("interface '{iface}' not found"),
        ));
    }
    protect_with_interface_index(fd, index, is_ipv6)
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_os = "macos"))
))]
fn protect_with_interface_name(_fd: RawFd, _iface: &str, _is_ipv6: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "interface socket protection is unsupported on this platform",
    ))
}

#[cfg(target_os = "macos")]
fn protect_with_interface_index(fd: RawFd, index: u32, is_ipv6: bool) -> io::Result<()> {
    // Darwin `<netinet/in.h>` defines IP_BOUND_IF = 25; `<netinet6/in6.h>` defines
    // IPV6_BOUND_IF = 125.
    const IPV6_BOUND_IF: libc::c_int = 125;
    let (level, option) = if is_ipv6 {
        (libc::IPPROTO_IPV6, IPV6_BOUND_IF)
    } else {
        (libc::IPPROTO_IP, libc::IP_BOUND_IF)
    };
    let value: libc::c_uint = index;
    // SAFETY: `value` lives for the call and `fd` is owned by the caller.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&value as *const libc::c_uint).cast(),
            std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn protect_with_interface_index(_fd: RawFd, _index: u32, _is_ipv6: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "interface-index socket protection requires macOS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_interface_names() {
        for bad in ["", "eth/0", "eth 0", "..", ".", "abcdefghijklmnop"] {
            assert!(validate_interface_name(bad).is_err(), "{bad}");
        }
        assert!(validate_interface_name("lo0").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn if_index_protector_fails_closed_at_zero() {
        use std::os::fd::AsRawFd;
        let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let protector = IfIndexSocketProtector::new(0);
        let error = protector
            .protect_fd(socket.as_raw_fd(), false)
            .expect_err("zero index must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_interface_protector_binds_loopback_v4_and_v6() {
        use std::os::fd::AsRawFd;
        let protector = InterfaceSocketProtector::new("lo0").expect("lo0");
        let v4 = std::net::UdpSocket::bind("127.0.0.1:0").expect("v4");
        protector.protect_fd(v4.as_raw_fd(), false).expect("v4 ok");
        let v6 = std::net::UdpSocket::bind("[::1]:0").expect("v6");
        protector.protect_fd(v6.as_raw_fd(), true).expect("v6 ok");
    }

    #[cfg(unix)]
    #[test]
    fn callback_protector_propagates_failure() {
        use std::os::fd::AsRawFd;
        let protector = socket_protector_fn(|_fd, _v6| Err(io::Error::other("vpn protect denied")));
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        let error = protector
            .protect_fd(socket.as_raw_fd(), false)
            .expect_err("must propagate");
        assert!(error.to_string().contains("vpn protect denied"));
    }
}
