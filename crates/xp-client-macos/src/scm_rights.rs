//! Unix domain socket peer-UID verification and `SCM_RIGHTS` fd transfer (ADR 0057).

use std::io;
use std::os::fd::{OwnedFd, RawFd};

/// Maximum JSON control frame accepted over the helper socket.
pub const MAX_CONTROL_FRAME_BYTES: usize = 16 * 1024;

/// Verifies that the connected Unix socket peer effective UID matches `allowed_uid`.
pub fn verify_peer_uid(stream_fd: RawFd, allowed_uid: u32) -> io::Result<u32> {
    xp_proxy_core::scm_rights::verify_peer_uid(stream_fd, allowed_uid)
}

/// Sends a bounded length-prefixed JSON payload with an optional `SCM_RIGHTS` descriptor.
pub fn send_json_with_optional_fd(
    stream_fd: RawFd,
    payload: &[u8],
    fd: Option<RawFd>,
) -> io::Result<()> {
    xp_proxy_core::scm_rights::send_json_with_optional_fd_bounded(
        stream_fd,
        payload,
        fd,
        MAX_CONTROL_FRAME_BYTES,
    )
}

/// Receives a bounded length-prefixed JSON payload and any attached `SCM_RIGHTS` descriptor.
pub fn recv_json_with_optional_fd(stream_fd: RawFd) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    xp_proxy_core::scm_rights::recv_json_with_optional_fd_bounded(
        stream_fd,
        MAX_CONTROL_FRAME_BYTES,
    )
}
