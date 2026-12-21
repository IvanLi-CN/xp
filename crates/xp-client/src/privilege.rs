//! Privilege split between the daemon and the core (ADR 0052).
//!
//! The daemon keeps root because it owns the two privileged objects on a router: the TUN
//! device, which needs `CAP_NET_ADMIN`, and the installed binary that a page-triggered
//! upgrade replaces. The core is the process that parses packets and terminates TCP, so it
//! runs as its own account and receives the objects it needs as inherited descriptors
//! instead of opening them itself.
//!
//! The one capability the core keeps is CAP_NET_RAW, and only when the document asks it to
//! bind its own outbound sockets to the WAN interface (ADR 0049): SO_BINDTODEVICE is gated
//! by that capability alone, so an otherwise unprivileged core would fail every dial with
//! EPERM.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

/// Account the core drops to. The package creates it and removes it again on uninstall, so
/// a development host without it keeps the core as root and the host gates keep running.
pub const CORE_USER: &str = "xp-client";

/// Environment variable carrying the inherited TUN descriptor number.
pub const TUN_FD_ENV: &str = "XP_CLIENT_TUN_FD";
/// Environment variable carrying the inherited read-only configuration descriptor.
pub const CONFIG_FD_ENV: &str = "XP_CLIENT_CONFIG_FD";

/// Resolves [`CORE_USER`] to `(uid, gid)`, or `None` when the account is absent.
pub fn core_account() -> Option<(u32, u32)> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd(&text, CORE_USER)
}

/// Picks one account out of a passwd document.
pub fn parse_passwd(text: &str, name: &str) -> Option<(u32, u32)> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        let _password = fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        let gid = fields.next()?.parse().ok()?;
        Some((uid, gid))
    })
}

/// Clears `FD_CLOEXEC` so the descriptor survives the `exec` that starts the core.
pub fn inherit(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is open for the caller's lifetime and `fcntl` only reads and rewrites
    // flags on it; no pointer is involved.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads an inherited descriptor number out of the environment.
pub fn inherited_fd(name: &str) -> Option<RawFd> {
    std::env::var(name).ok()?.parse().ok()
}

/// Takes ownership of a descriptor the daemon passed to this process.
///
/// # Safety
///
/// `fd` must be an open descriptor this process owns exclusively: the caller must not also
/// hold an `OwnedFd` for it. A duplicated number makes `OwnedFd` close a descriptor another
/// owner may still use.
pub unsafe fn adopt(fd: RawFd) -> OwnedFd {
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// SO_BINDTODEVICE is the core's only privileged call, and CAP_NET_RAW the only capability
/// that gates it.
#[cfg(target_os = "linux")]
const CAP_NET_RAW: u32 = 13;
/// The id change itself needs these three. All four bits live in the low word, so one
/// `CapData` entry holds the whole set.
#[cfg(target_os = "linux")]
const CAP_SETGID: u32 = 6;
#[cfg(target_os = "linux")]
const CAP_SETUID: u32 = 7;
#[cfg(target_os = "linux")]
const CAP_SETPCAP: u32 = 8;
/// prctl options libc does not export for Linux targets.
#[cfg(target_os = "linux")]
const PR_CAP_AMBIENT: libc::c_int = 47;
#[cfg(target_os = "linux")]
const PR_CAP_AMBIENT_RAISE: libc::c_int = 2;
/// _LINUX_CAPABILITY_VERSION_3: one 32-bit word per set holds capabilities 0-31, so the
/// kernel reads two words.
#[cfg(target_os = "linux")]
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// capset argument header. libc exports the syscall number per architecture but not this
/// ABI, so both structures are declared here.
#[cfg(target_os = "linux")]
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[cfg(target_os = "linux")]
unsafe fn capset(header: &mut CapHeader, data: &mut [CapData; 2]) -> io::Result<()> {
    // SAFETY: both pointers reference live, correctly laid out structures for the call.
    if unsafe { libc::syscall(libc::SYS_capset, header, data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Narrows the root sets and records CAP_NET_RAW as inheritable.
///
/// Writing the inheritable set needs CAP_SETPCAP in the *effective* set, and the id change
/// clears the effective set even under PR_SET_KEEPCAPS, so this has to run while the process
/// is still root. The permitted set keeps the capabilities the following `setgid`/`setuid`
/// themselves require.
#[cfg(target_os = "linux")]
unsafe fn prepare_net_raw() -> io::Result<()> {
    let mut header = CapHeader {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    let id_change = [CAP_SETGID, CAP_SETUID, CAP_SETPCAP]
        .into_iter()
        .fold(1u32 << CAP_NET_RAW, |bits, cap| bits | (1 << cap));
    data[0] = CapData {
        effective: id_change,
        permitted: id_change,
        inheritable: 1u32 << CAP_NET_RAW,
    };
    unsafe { capset(&mut header, &mut data) }
}

/// Raises CAP_NET_RAW into the ambient set, which is what carries it across `exec`: an
/// unprivileged binary is given permitted = effective = ambient.
#[cfg(target_os = "linux")]
unsafe fn raise_ambient_net_raw() -> io::Result<()> {
    // SAFETY: a prctl with integer arguments only.
    if unsafe {
        libc::prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_RAISE,
            CAP_NET_RAW as libc::c_ulong,
            0,
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Drops every supplementary group, then the group id, then the user id, keeping CAP_NET_RAW
/// when keep_net_raw is set.
///
/// Runs inside pre_exec, so the order is the kernel's requirement, not a preference: once
/// setuid has run the process can no longer drop groups, and PR_SET_KEEPCAPS has to precede
/// it or the id change clears the capability set. No allocation.
///
/// # Safety
///
/// Call this only from a Command::pre_exec closure, that is in a forked child before exec.
#[cfg(target_os = "linux")]
pub unsafe fn drop_to(uid: u32, gid: u32, keep_net_raw: bool) -> io::Result<()> {
    // SAFETY: three id syscalls and one capability handoff, all on the calling process.
    if keep_net_raw {
        unsafe { prepare_net_raw()? };
        // Without this the id change clears the permitted set as well, and the ambient raise
        // below then has nothing to draw on.
        if unsafe { libc::prctl(libc::PR_SET_KEEPCAPS, 1 as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if !keep_net_raw {
        return Ok(());
    }
    unsafe { raise_ambient_net_raw() }
}

#[cfg(not(target_os = "linux"))]
/// Non-Linux stub for the privilege drop.
///
/// # Safety
/// Always returns an error; no caller preconditions apply.
pub unsafe fn drop_to(_uid: u32, _gid: u32, _keep_net_raw: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the privilege split requires Linux",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/ash\n\
        daemon:*:65534:65534:daemon:/var:/bin/false\n\
        xp-client:x:1000:1000:XP client:/var:/sbin/nologin\n";

    #[test]
    fn resolves_the_core_account() {
        assert_eq!(parse_passwd(PASSWD, CORE_USER), Some((1000, 1000)));
    }

    #[test]
    fn ignores_a_prefix_of_the_requested_name() {
        // `xp` must not answer for `xp-client`, or a renamed package would run as the wrong
        // account.
        assert_eq!(parse_passwd(PASSWD, "xp"), None);
        let two = "xp-client:x:7:7\nxp-client-extra:x:8:8\n";
        assert_eq!(parse_passwd(two, "xp-client"), Some((7, 7)));
    }

    #[test]
    fn rejects_a_malformed_line_instead_of_inventing_ids() {
        assert_eq!(parse_passwd("xp-client:x:zz:7\n", CORE_USER), None);
        assert_eq!(parse_passwd("xp-client\n", CORE_USER), None);
    }
}
