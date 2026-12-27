use super::*;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use xp_client::packet_io::PacketIo;
use xp_client::unix_packet_io::{UnixFdPacketIo, UtunPacketIo};

struct SocketpairAllocator {
    peer: Mutex<Option<OwnedFd>>,
}

impl SocketpairAllocator {
    fn new() -> Self {
        Self {
            peer: Mutex::new(None),
        }
    }

    fn take_peer(&self) -> OwnedFd {
        self.peer.lock().expect("peer").take().expect("peer fd")
    }
}

impl UtunAllocator for SocketpairAllocator {
    fn allocate(&self, _mtu: u16) -> Result<(OwnedFd, String)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        *self.peer.lock().expect("peer") = Some(b);
        Ok((a, "utun99".to_owned()))
    }
}

struct RecordingRouteOps {
    applied: AtomicBool,
    rolled_back: AtomicBool,
}

impl RecordingRouteOps {
    fn new() -> Self {
        Self {
            applied: AtomicBool::new(false),
            rolled_back: AtomicBool::new(false),
        }
    }
}

impl RouteDnsOps for RecordingRouteOps {
    fn apply(&self, _utun_name: &str, _mtu: u16, _bypass_ips: &[IpAddr]) -> Result<()> {
        self.applied.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn rollback(&self, _utun_name: &str) -> Result<()> {
        self.rolled_back.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn scratch_sock(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "xp-tun-helper-{tag}-{}-{nanos}.sock",
        std::process::id()
    ))
}

#[test]
fn rejects_unauthorized_peer_uid() {
    let sock = scratch_sock("unauth");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc = Arc::new(SocketpairAllocator::new());
    let ops = Arc::new(RecordingRouteOps::new());
    let my_uid = unsafe { libc::geteuid() };

    let ops_bg = Arc::clone(&ops);
    let alloc_bg = Arc::clone(&alloc);
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_helper_connection(stream, my_uid.saturating_add(1), alloc_bg, ops_bg)
    });

    let err = TunHelperClient::open(&sock, 1420, vec![]).expect_err("must reject wrong uid");
    assert!(err.to_string().contains("unauthorized_peer"), "{err}");
    assert!(handle.join().unwrap().is_err());
    assert!(!ops.applied.load(Ordering::SeqCst));
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn scm_rights_transfers_utun_fd_and_rolls_back_on_drop() {
    let sock = scratch_sock("transfer");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc = Arc::new(SocketpairAllocator::new());
    let ops = Arc::new(RecordingRouteOps::new());
    let my_uid = unsafe { libc::geteuid() };

    let alloc_bg = Arc::clone(&alloc);
    let ops_bg = Arc::clone(&ops);
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_helper_connection(stream, my_uid, alloc_bg, ops_bg)
    });

    let (client, received_fd) = TunHelperClient::open(&sock, 1420, vec![]).unwrap();
    assert_eq!(client.utun_name(), "utun99");
    assert!(ops.applied.load(Ordering::SeqCst));

    // Confirm IPv4 utun framing happens directly in-process over transferred fd.
    let mut main_io = UtunPacketIo::new(received_fd, 1420).unwrap();
    let mut peer_io = UnixFdPacketIo::new(alloc.take_peer()).unwrap();
    let pkt = [0x45u8, 0, 0, 20, 10, 0, 0, 1];
    main_io.write_packet(&pkt).await.unwrap();
    let mut wire = [0u8; 64];
    let n = peer_io.read_packet(&mut wire).await.unwrap();
    assert_eq!(&wire[..4], &[0, 0, 0, 2]);
    assert_eq!(&wire[4..n], &pkt);

    // Drop helper client abruptly (simulates main process SIGKILL) -> rollback fires.
    drop(client);
    handle.join().unwrap().unwrap();
    assert!(ops.rolled_back.load(Ordering::SeqCst));
    let _ = std::fs::remove_file(&sock);
}
