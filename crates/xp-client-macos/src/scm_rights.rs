//! Unix domain socket peer-UID verification and `SCM_RIGHTS` fd transfer (ADR 0057).

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Maximum JSON control frame accepted over the helper socket.
pub const MAX_CONTROL_FRAME_BYTES: usize = 16 * 1024;

/// Verifies that the connected Unix socket peer effective UID matches `allowed_uid`.
pub fn verify_peer_uid(stream_fd: RawFd, allowed_uid: u32) -> io::Result<u32> {
    let peer_uid = query_peer_uid(stream_fd)?;
    if peer_uid != allowed_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer uid {peer_uid} rejected; expected {allowed_uid}"),
        ));
    }
    Ok(peer_uid)
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn query_peer_uid(stream_fd: RawFd) -> io::Result<u32> {
    // Safety: `xucred` is zero-initialized and populated by `getsockopt(LOCAL_PEERCRED)`.
    let mut cred: libc::xucred = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<libc::xucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream_fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERCRED,
            (&mut cred as *mut libc::xucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != mem::size_of::<libc::xucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated xucred from LOCAL_PEERCRED",
        ));
    }
    if cred.cr_version != libc::XUCRED_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected xucred version from LOCAL_PEERCRED",
        ));
    }
    Ok(cred.cr_uid)
}

#[cfg(target_os = "linux")]
fn query_peer_uid(stream_fd: RawFd) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream_fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated ucred from SO_PEERCRED",
        ));
    }
    Ok(cred.uid)
}

/// Sends a bounded length-prefixed JSON payload with an optional `SCM_RIGHTS` descriptor.
pub fn send_json_with_optional_fd(
    stream_fd: RawFd,
    payload: &[u8],
    fd: Option<RawFd>,
) -> io::Result<()> {
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control payload exceeds frame limit",
        ));
    }
    let len_be = (payload.len() as u32).to_be_bytes();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_be);
    frame.extend_from_slice(payload);

    let mut iov = libc::iovec {
        iov_base: frame.as_mut_ptr().cast(),
        iov_len: frame.len(),
    };
    // Safety: `msghdr` and ancillary control buffer are properly aligned and sized.
    let cmsg_space = unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as u32) as usize };
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(mem::size_of::<u64>())];
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    if let Some(raw_fd) = fd {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(mem::size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                (&raw_fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                mem::size_of::<RawFd>(),
            );
        }
    }

    let sent = loop {
        let rc = unsafe { libc::sendmsg(stream_fd, &msg, 0) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    if (sent as usize) != frame.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short sendmsg on helper control socket",
        ));
    }
    Ok(())
}

/// Receives a bounded length-prefixed JSON payload and any attached `SCM_RIGHTS` descriptor.
pub fn recv_json_with_optional_fd(stream_fd: RawFd) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut hdr = [0u8; 4];
    let (hdr_len, fd_from_hdr) = recv_chunk(stream_fd, &mut hdr)?;
    if hdr_len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "helper control socket closed",
        ));
    }
    if hdr_len < 4 {
        read_exact_plain(stream_fd, &mut hdr[hdr_len..])?;
    }
    let payload_len = u32::from_be_bytes(hdr) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame exceeds maximum allowed size",
        ));
    }
    let mut body = vec![0u8; payload_len];
    let mut received_fd = fd_from_hdr;
    let mut offset = 0usize;
    while offset < payload_len {
        let (n, maybe_fd) = recv_chunk(stream_fd, &mut body[offset..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated control frame body",
            ));
        }
        if received_fd.is_none() {
            received_fd = maybe_fd;
        }
        offset += n;
    }
    Ok((body, received_fd))
}

fn read_exact_plain(stream_fd: RawFd, buf: &mut [u8]) -> io::Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let n = unsafe {
            libc::recv(
                stream_fd,
                buf[offset..].as_mut_ptr().cast(),
                buf.len() - offset,
                0,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading control frame header",
            ));
        }
        offset += n as usize;
    }
    Ok(())
}

fn recv_chunk(stream_fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as u32) as usize };
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(mem::size_of::<u64>())];
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let n = loop {
        let rc = unsafe { libc::recvmsg(stream_fd, &mut msg, 0) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ancillary SCM_RIGHTS control message truncated",
        ));
    }
    let min_cmsg_len = unsafe { libc::CMSG_LEN(mem::size_of::<RawFd>() as u32) as usize };
    let mut out_fd = None;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                && ((*cmsg).cmsg_len as usize) >= min_cmsg_len
            {
                let mut raw: RawFd = -1;
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    (&mut raw as *mut RawFd).cast::<u8>(),
                    mem::size_of::<RawFd>(),
                );
                if raw >= 0 {
                    let owned = OwnedFd::from_raw_fd(raw);
                    let flags = libc::fcntl(owned.as_raw_fd(), libc::F_GETFD);
                    if flags >= 0 {
                        let _ =
                            libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                    out_fd = Some(owned);
                    break;
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok((n as usize, out_fd))
}
