//! Unix domain socket peer-UID verification and bounded `SCM_RIGHTS` frame transfer.
//!
//! Shared between the macOS Privileged TUN Helper (`16 KiB` cap, blocking `UnixStream`)
//! and the OpenWrt daemon/core control endpoint (`1 MiB` cap, Tokio `UnixStream`).

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::Interest;
use tokio::net::UnixStream;

#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_FLAGS: libc::c_int = 0;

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

#[cfg(any(target_os = "linux", target_os = "android"))]
fn query_peer_uid(stream_fd: RawFd) -> io::Result<u32> {
    // Safety: `ucred` is zero-initialized and populated by `getsockopt(SO_PEERCRED)`.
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

fn encode_frame(payload: &[u8], max_frame_bytes: usize) -> io::Result<Vec<u8>> {
    if payload.len() > max_frame_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "control payload {} bytes exceeds frame limit {max_frame_bytes}",
                payload.len()
            ),
        ));
    }
    let len_be = (payload.len() as u32).to_be_bytes();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_be);
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn try_sendmsg_with_optional_fd(
    stream_fd: RawFd,
    data: &[u8],
    fd: Option<RawFd>,
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // Safety: `msghdr` and ancillary control buffer are aligned and sized via `CMSG_SPACE`.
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

    let rc = unsafe { libc::sendmsg(stream_fd, &msg, SEND_FLAGS) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc as usize)
    }
}

fn try_send_plain(stream_fd: RawFd, data: &[u8]) -> io::Result<usize> {
    // Safety: `data` is valid readable memory for `data.len()` bytes.
    let rc = unsafe { libc::send(stream_fd, data.as_ptr().cast(), data.len(), SEND_FLAGS) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc as usize)
    }
}

/// Sends a bounded length-prefixed JSON payload with an optional `SCM_RIGHTS` descriptor
/// on a blocking Unix socket, looping for partial writes after the initial `sendmsg`.
pub fn send_json_with_optional_fd_bounded(
    stream_fd: RawFd,
    payload: &[u8],
    fd: Option<RawFd>,
    max_frame_bytes: usize,
) -> io::Result<()> {
    let frame = encode_frame(payload, max_frame_bytes)?;
    let mut offset = 0usize;
    let mut fd_to_send = fd;
    while offset < frame.len() {
        let res = if let Some(raw_fd) = fd_to_send {
            try_sendmsg_with_optional_fd(stream_fd, &frame[offset..], Some(raw_fd))
        } else {
            try_send_plain(stream_fd, &frame[offset..])
        };
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "zero-byte send on control socket",
                ));
            }
            Ok(n) => {
                fd_to_send = None;
                offset += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Receives a bounded length-prefixed JSON payload and any attached `SCM_RIGHTS` descriptor
/// on a blocking Unix socket.
pub fn recv_json_with_optional_fd_bounded(
    stream_fd: RawFd,
    max_frame_bytes: usize,
) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut hdr = [0u8; 4];
    let (hdr_len, fd_from_hdr) = recv_chunk_blocking(stream_fd, &mut hdr)?;
    if hdr_len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "control socket closed",
        ));
    }
    if hdr_len < 4 {
        read_exact_plain_blocking(stream_fd, &mut hdr[hdr_len..])?;
    }
    let payload_len = u32::from_be_bytes(hdr) as usize;
    if payload_len > max_frame_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("control frame {payload_len} exceeds limit {max_frame_bytes}"),
        ));
    }
    let mut body = vec![0u8; payload_len];
    let mut received_fd = fd_from_hdr;
    let mut offset = 0usize;
    while offset < payload_len {
        let (n, maybe_fd) = recv_chunk_blocking(stream_fd, &mut body[offset..])?;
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

/// Sends a bounded length-prefixed JSON payload with an optional `SCM_RIGHTS` descriptor
/// over a Tokio non-blocking `UnixStream`.
pub async fn send_async_json_with_optional_fd_bounded(
    stream: &UnixStream,
    payload: &[u8],
    fd: Option<RawFd>,
    max_frame_bytes: usize,
) -> io::Result<()> {
    let frame = encode_frame(payload, max_frame_bytes)?;
    let mut offset = 0usize;
    let mut fd_to_send = fd;
    while offset < frame.len() {
        stream.writable().await?;
        let chunk = &frame[offset..];
        let maybe_fd = fd_to_send;
        let res = stream.try_io(Interest::WRITABLE, || {
            let raw = stream.as_raw_fd();
            if let Some(attach) = maybe_fd {
                try_sendmsg_with_optional_fd(raw, chunk, Some(attach))
            } else {
                try_send_plain(raw, chunk)
            }
        });
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "zero-byte send on async control socket",
                ));
            }
            Ok(n) => {
                fd_to_send = None;
                offset += n;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Receives a bounded length-prefixed JSON payload and any attached `SCM_RIGHTS` descriptor
/// over a Tokio non-blocking `UnixStream`. Returns `Ok(None)` on clean EOF before the header.
pub async fn recv_async_json_with_optional_fd_bounded(
    stream: &UnixStream,
    max_frame_bytes: usize,
) -> io::Result<Option<(Vec<u8>, Option<OwnedFd>)>> {
    let mut hdr = [0u8; 4];
    let (hdr_first, mut received_fd) = loop {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || {
            recv_chunk_once(stream.as_raw_fd(), &mut hdr)
        }) {
            Ok(pair) => break pair,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    };
    if hdr_first == 0 {
        return Ok(None);
    }
    let mut hdr_offset = hdr_first;
    while hdr_offset < 4 {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || {
            recv_chunk_once(stream.as_raw_fd(), &mut hdr[hdr_offset..])
        }) {
            Ok((0, _)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading control frame header",
                ));
            }
            Ok((n, maybe_fd)) => {
                if received_fd.is_none() {
                    received_fd = maybe_fd;
                }
                hdr_offset += n;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    let payload_len = u32::from_be_bytes(hdr) as usize;
    if payload_len > max_frame_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("control frame {payload_len} exceeds limit {max_frame_bytes}"),
        ));
    }
    let mut body = vec![0u8; payload_len];
    let mut offset = 0usize;
    while offset < payload_len {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || {
            recv_chunk_once(stream.as_raw_fd(), &mut body[offset..])
        }) {
            Ok((0, _)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated control frame body",
                ));
            }
            Ok((n, maybe_fd)) => {
                if received_fd.is_none() {
                    received_fd = maybe_fd;
                }
                offset += n;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(Some((body, received_fd)))
}

fn read_exact_plain_blocking(stream_fd: RawFd, buf: &mut [u8]) -> io::Result<()> {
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

fn recv_chunk_blocking(stream_fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    loop {
        match recv_chunk_once(stream_fd, buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn recv_chunk_once(stream_fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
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

    let n = unsafe { libc::recvmsg(stream_fd, &mut msg, 0) };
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
                    if out_fd.is_none() {
                        out_fd = Some(owned);
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok((n as usize, out_fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream as StdUnixStream;

    fn dgram_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair failed: {}", io::Error::last_os_error());
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[test]
    fn blocking_round_trip_transfers_fd_and_enforces_limit() {
        let (tx, rx) = StdUnixStream::pair().expect("pair");
        let (passed_tx, passed_rx) = dgram_pair();
        let payload = br#"{"op":"attach"}"#;
        send_json_with_optional_fd_bounded(
            tx.as_raw_fd(),
            payload,
            Some(passed_tx.as_raw_fd()),
            16 * 1024,
        )
        .expect("send");
        drop(passed_tx);
        let (body, got_fd) =
            recv_json_with_optional_fd_bounded(rx.as_raw_fd(), 16 * 1024).expect("recv");
        assert_eq!(body, payload);
        let got_fd = got_fd.expect("attached fd");
        let mut writer = std::fs::File::from(got_fd);
        writer.write_all(b"ping").expect("write fd");
        let mut reader = std::fs::File::from(passed_rx);
        let mut buf = [0u8; 8];
        let n = reader.read(&mut buf).expect("read fd");
        assert_eq!(&buf[..n], b"ping");

        let err = send_json_with_optional_fd_bounded(tx.as_raw_fd(), &[1u8; 32], None, 16)
            .expect_err("must reject oversize");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn async_round_trip_handles_512k_frame_fd_and_eof() {
        let (tx, rx) = UnixStream::pair().expect("async pair");
        let (passed_tx, passed_rx) = dgram_pair();
        let payload = vec![0x5au8; 512 * 1024];
        let send_payload = payload.clone();
        let sender = tokio::spawn(async move {
            send_async_json_with_optional_fd_bounded(
                &tx,
                &send_payload,
                Some(passed_tx.as_raw_fd()),
                1 << 20,
            )
            .await
            .expect("send 512k");
            drop(passed_tx);
            drop(tx);
        });
        let (body, got_fd) = recv_async_json_with_optional_fd_bounded(&rx, 1 << 20)
            .await
            .expect("recv 512k")
            .expect("frame present");
        assert_eq!(body, payload);
        let mut writer = std::fs::File::from(got_fd.expect("fd attached"));
        writer.write_all(b"ok").expect("write fd");
        let mut reader = std::fs::File::from(passed_rx);
        let mut buf = [0u8; 4];
        let n = reader.read(&mut buf).expect("read fd");
        assert_eq!(&buf[..n], b"ok");
        sender.await.expect("sender task");

        assert!(
            recv_async_json_with_optional_fd_bounded(&rx, 1 << 20)
                .await
                .expect("eof ok")
                .is_none()
        );
    }
}
