//! Privilege split between the daemon and the core (ADR 0052).
//!
//! The daemon keeps root because it owns the two privileged objects on a router: the TUN
//! device, which needs `CAP_NET_ADMIN`, and the installed binary that a page-triggered
//! upgrade replaces. The core is the process that parses packets and terminates TCP, so it
//! runs as its own account and receives the objects it needs as inherited descriptors
//! instead of opening them itself.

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
pub fn adopt(fd: RawFd) -> OwnedFd {
    // SAFETY: the daemon opened this descriptor, cleared `CLOEXEC` on it and gave its number
    // to exactly this child, so the child is the only owner.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Drops every supplementary group, then the group id, then the user id.
///
/// Runs inside `pre_exec`, so the order is the kernel's requirement, not a preference: once
/// `setuid` has run the process can no longer drop groups. Only three syscalls, no
/// allocation.
///
/// # Safety
///
/// Call this only from a `Command::pre_exec` closure, that is in a forked child before
/// `exec`.
pub unsafe fn drop_to(uid: u32, gid: u32) -> io::Result<()> {
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
