use super::*;
use crate::macos_dns::TemporaryDnsRegistrar;
use crate::system_proxy::CommandRunner;
use std::os::fd::FromRawFd;
use std::sync::Mutex;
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
    fn apply(
        &self,
        _utun_name: &str,
        _mtu: u16,
        _bypass_ips: &[IpAddr],
        _own_utuns: &[String],
    ) -> Result<()> {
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

struct RecordingDnsLease(Arc<AtomicBool>);

impl Drop for RecordingDnsLease {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct RecordingDnsRegistrar {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    dropped: Arc<AtomicBool>,
}

impl RecordingDnsRegistrar {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl TemporaryDnsRegistrar for RecordingDnsRegistrar {
    fn register(&self, utun_name: &str, servers: &[&str]) -> Result<Box<dyn Send>> {
        self.calls.lock().expect("dns calls").push((
            utun_name.to_owned(),
            servers.iter().map(|s| (*s).to_owned()).collect(),
        ));
        Ok(Box::new(RecordingDnsLease(Arc::clone(&self.dropped))))
    }
}

struct FakeOsRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl FakeOsRunner {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl CommandRunner for FakeOsRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        self.calls.lock().expect("calls").push((
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        ));
        match (program, args) {
            ("/sbin/route", ["-n", "get", "-net", _]) => {
                Ok("  gateway: 10.0.0.1\n  interface: utun7\n".to_owned())
            }
            ("/usr/sbin/networksetup", ["-getdnsservers", "Wi-Fi"]) => Ok("223.5.5.5\n".to_owned()),
            ("/usr/sbin/networksetup", ["-getdnsservers", "USB LAN"]) => {
                Ok("There aren't any DNS Servers set on USB LAN.\n".to_owned())
            }
            _ => Ok(String::new()),
        }
    }
}

fn scratch_snapshot(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("xp-tun-dns-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("dns-snapshot.json")
}

#[test]
fn os_route_dns_ops_steers_dns_without_lo0_routes_and_rolls_back() {
    let snap = scratch_snapshot("apply");
    let runner = Arc::new(FakeOsRunner::new());
    let registrar = Arc::new(RecordingDnsRegistrar::new());
    let ops = OsRouteDnsOps::with_registrar(runner.clone(), snap.clone(), registrar.clone());
    let bypass: Vec<IpAddr> = vec!["198.51.100.10".parse().unwrap()];

    ops.apply("utun7", 1420, &bypass, &[]).unwrap();
    assert!(!snap.exists());

    // Ensure Darwin-safe 8 sub-ranges (no 0.0.0.0/1, no lo0) and SCDynamicStore DNS lease.
    {
        let calls = runner.calls.lock().unwrap();
        assert!(!calls.iter().any(|(_, a)| a.iter().any(|s| s == "lo0")));
        assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
        assert!(calls.iter().any(|(p, a)| {
            p == "/sbin/ifconfig"
                && a == &vec![
                    "utun7",
                    "inet",
                    "10.0.0.2",
                    "10.0.0.1",
                    "netmask",
                    "255.255.255.252",
                    "mtu",
                    "1420",
                    "up",
                ]
        }));
        assert!(!calls.iter().any(|(p, a)| {
            p == "/sbin/route" && a == &vec!["-n", "add", "-net", "0.0.0.0/1", "10.0.0.1"]
        }));
        for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
            assert!(
                calls.iter().any(|(p, a)| {
                    p == "/sbin/route" && a == &vec!["-n", "add", "-net", cidr, "10.0.0.1"]
                }),
                "missing route add {cidr}"
            );
        }
        let dns_calls = registrar.calls.lock().unwrap();
        assert_eq!(
            dns_calls.as_slice(),
            &[("utun7".to_owned(), vec!["10.0.0.1".to_owned()])]
        );
        assert!(!registrar.dropped.load(Ordering::SeqCst));
    }

    ops.rollback("utun7").unwrap();
    assert!(registrar.dropped.load(Ordering::SeqCst));
    let calls = runner.calls.lock().unwrap();
    for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
        assert!(
            calls.iter().any(|(p, a)| {
                p == "/sbin/route" && a == &vec!["-n", "delete", "-net", cidr, "10.0.0.1"]
            }),
            "missing route delete {cidr}"
        );
    }
    assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

#[test]
fn os_route_dns_ops_recovers_stale_snapshot_on_startup() {
    let snap = scratch_snapshot("recover");
    let stale = TunDnsSnapshot {
        services: vec![
            DnsServiceSnapshot {
                service: "Wi-Fi".to_owned(),
                servers: vec!["223.5.5.5".to_owned()],
            },
            DnsServiceSnapshot {
                service: "USB LAN".to_owned(),
                servers: Vec::new(),
            },
        ],
    };
    std::fs::write(&snap, serde_json::to_vec(&stale).unwrap()).unwrap();
    let runner = Arc::new(FakeOsRunner::new());
    let ops = OsRouteDnsOps::with_snapshot_path(runner.clone(), snap.clone());

    ops.recover_stale().unwrap();
    assert!(!snap.exists());
    let calls = runner.calls.lock().unwrap();
    assert!(calls.iter().any(|(p, a)| {
        p == "/usr/sbin/networksetup" && a == &vec!["-setdnsservers", "Wi-Fi", "223.5.5.5"]
    }));
    assert!(calls.iter().any(|(p, a)| {
        p == "/usr/sbin/networksetup" && a == &vec!["-setdnsservers", "USB LAN", "Empty"]
    }));
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

#[test]
fn abrupt_eof_restores_saved_dns_snapshot() {
    let snap = scratch_snapshot("eof");
    let sock = scratch_sock("eof-dns");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc = Arc::new(SocketpairAllocator::new());
    let runner = Arc::new(FakeOsRunner::new());
    let registrar = Arc::new(RecordingDnsRegistrar::new());
    let ops: Arc<dyn RouteDnsOps> = Arc::new(OsRouteDnsOps::with_registrar(
        runner.clone(),
        snap.clone(),
        registrar.clone(),
    ));
    let my_uid = unsafe { libc::geteuid() };

    let alloc_bg = Arc::clone(&alloc);
    let ops_bg = Arc::clone(&ops);
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_helper_connection(stream, my_uid, alloc_bg, ops_bg)
    });

    let (client, _fd) = TunHelperClient::open(&sock, 1420, vec![]).unwrap();
    assert!(!snap.exists());
    assert!(!registrar.dropped.load(Ordering::SeqCst));
    drop(client);
    handle.join().unwrap().unwrap();
    assert!(registrar.dropped.load(Ordering::SeqCst));
    let calls = runner.calls.lock().unwrap();
    assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
    for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
        assert!(
            calls.iter().any(|(p, a)| {
                p == "/sbin/route" && a == &vec!["-n", "delete", "-net", cidr, "10.0.0.1"]
            }),
            "missing route delete {cidr}"
        );
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

struct OrderDnsRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl CommandRunner for OrderDnsRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        self.calls.lock().expect("calls").push((
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        ));
        match (program, args) {
            ("/sbin/route", ["-n", "get", "default"]) => {
                Ok("  gateway: 192.168.1.1\n  interface: en0\n".to_owned())
            }
            ("/sbin/route", ["-n", "get", "-net", _]) => {
                Ok("  gateway: 10.0.0.1\n  interface: utun7\n".to_owned())
            }
            _ => Ok(String::new()),
        }
    }
}

#[test]
fn os_route_dns_ops_clears_stale_split_routes_and_targets_active_service() {
    let snap = scratch_snapshot("stale-order");
    let runner = Arc::new(OrderDnsRunner {
        calls: Mutex::new(Vec::new()),
    });
    let registrar = Arc::new(RecordingDnsRegistrar::new());
    let ops = OsRouteDnsOps::with_registrar(runner.clone(), snap.clone(), registrar.clone());
    ops.apply("utun7", 1420, &[], &[]).unwrap();

    let calls = runner.calls.lock().unwrap();
    let del_pos = calls
        .iter()
        .position(|(p, a)| {
            p == "/sbin/route" && a == &vec!["-n", "delete", "-net", "0.0.0.0/1", "10.0.0.1"]
        })
        .expect("stale 0.0.0.0/1 delete");
    let add_pos = calls
        .iter()
        .position(|(p, a)| {
            p == "/sbin/route" && a == &vec!["-n", "add", "-net", "1.0.0.0/8", "10.0.0.1"]
        })
        .expect("1.0.0.0/8 add");
    assert!(del_pos < add_pos);
    assert!(!calls.iter().any(|(p, a)| {
        p == "/sbin/route" && a == &vec!["-n", "add", "-net", "0.0.0.0/1", "10.0.0.1"]
    }));
    assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
    assert_eq!(registrar.calls.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

struct ForeignTunRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl CommandRunner for ForeignTunRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        self.calls.lock().expect("calls").push((
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        ));
        match (program, args) {
            ("/sbin/route", ["-n", "get", "1.1.1.1" | "128.0.0.1"]) => {
                Ok("  gateway: 198.18.0.1\n  interface: utun9\n".to_owned())
            }
            ("/sbin/route", ["-n", "get", "-net", _]) => {
                Ok("  gateway: 198.18.0.1\n  interface: utun9\n".to_owned())
            }
            ("/sbin/route", ["-n", "delete", ..]) => bail!("not in table"),
            _ => Ok(String::new()),
        }
    }
}

#[test]
fn os_route_dns_ops_refuses_foreign_split_tun_without_clobbering_routes() {
    let snap = scratch_snapshot("foreign-tun");
    let sock = scratch_sock("foreign-tun");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc = Arc::new(SocketpairAllocator::new());
    let runner = Arc::new(ForeignTunRunner {
        calls: Mutex::new(Vec::new()),
    });
    let registrar = Arc::new(RecordingDnsRegistrar::new());
    let ops: Arc<dyn RouteDnsOps> = Arc::new(OsRouteDnsOps::with_registrar(
        runner.clone(),
        snap.clone(),
        registrar.clone(),
    ));
    let my_uid = unsafe { libc::geteuid() };

    let alloc_bg = Arc::clone(&alloc);
    let ops_bg = Arc::clone(&ops);
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_helper_connection(stream, my_uid, alloc_bg, ops_bg)
    });

    let err = TunHelperClient::open(&sock, 1420, vec![]).expect_err("must refuse utun9");
    let msg = err.to_string();
    assert!(msg.contains("route_apply_failed"), "{msg}");
    assert!(msg.contains("utun9"), "{msg}");
    handle.join().unwrap().unwrap();
    assert!(alloc.peer.lock().unwrap().is_none());
    assert!(!snap.exists());
    assert!(registrar.calls.lock().unwrap().is_empty());

    // Direct rollback and stale recovery must never delete foreign routes either.
    ops.rollback("utun7").unwrap();
    ops.recover_stale().unwrap();

    let calls = runner.calls.lock().unwrap();
    assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
    assert!(!calls.iter().any(|(p, _)| p == "/usr/bin/dscacheutil"));
    assert!(!calls.iter().any(|(p, _)| p == "/usr/bin/killall"));
    assert!(
        !calls
            .iter()
            .any(|(p, a)| p == "/sbin/route" && a.iter().any(|s| s == "delete"))
    );
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

#[test]
fn concurrent_status_and_duplicate_open_work_while_tun_active() {
    let sock = scratch_sock("concurrent");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc = Arc::new(SocketpairAllocator::new());
    let ops = Arc::new(RecordingRouteOps::new());
    let my_uid = unsafe { libc::geteuid() };
    let active: ActiveSessions = Arc::new(Mutex::new(BTreeMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));

    let server_handle = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..4 {
            let (stream, _) = listener.accept().unwrap();
            let alloc = Arc::clone(&alloc);
            let ops = Arc::clone(&ops);
            let active = Arc::clone(&active);
            let next_id = Arc::clone(&next_id);
            workers.push(std::thread::spawn(move || {
                handle_helper_connection_shared(stream, my_uid, alloc, ops, active, next_id)
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let (client, _fd) = TunHelperClient::open(&sock, 1420, vec![]).unwrap();
    let status = TunHelperClient::status(&sock).expect("status while active");
    assert_eq!(status, (true, Some("utun99".to_owned())));

    let dup_err = TunHelperClient::open(&sock, 1420, vec![]).expect_err("duplicate open");
    assert!(dup_err.to_string().contains("already_open"), "{dup_err}");

    client.close().unwrap();
    let after = TunHelperClient::status(&sock).expect("status after close");
    assert_eq!(after, (false, None));

    server_handle.join().unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn recover_stale_cleans_orphaned_split_routes_without_dns_snapshot() {
    let snap = scratch_snapshot("recover-no-snap");
    assert!(!snap.exists());
    let runner = Arc::new(FakeOsRunner::new());
    let ops = OsRouteDnsOps::with_snapshot_path(runner.clone(), snap.clone());

    ops.recover_stale().unwrap();
    let calls = runner.calls.lock().unwrap();
    assert!(calls.iter().any(|(p, a)| {
        p == "/sbin/route" && a == &vec!["-n", "delete", "-net", "0.0.0.0/1", "10.0.0.1"]
    }));
    for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
        assert!(
            calls.iter().any(|(p, a)| {
                p == "/sbin/route" && a == &vec!["-n", "delete", "-net", cidr, "10.0.0.1"]
            }),
            "missing stale route delete {cidr}"
        );
    }
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

struct ShadowedHostRouteRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl CommandRunner for ShadowedHostRouteRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        self.calls.lock().expect("calls").push((
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        ));
        match (program, args) {
            // A narrower /32 route shadows 8.8.8.8 on en0, while exact -net lookup matches XP.
            ("/sbin/route", ["-n", "get", "8.8.8.8"]) => {
                Ok("  destination: 8.8.8.8\n  gateway: 192.168.1.1\n  interface: en0\n".to_owned())
            }
            ("/sbin/route", ["-n", "get", "-net", "8.0.0.0/5"]) => {
                Ok("  destination: 8.0.0.0\n  gateway: 10.0.0.1\n  interface: utun7\n".to_owned())
            }
            ("/sbin/route", ["-n", "get", "-net", _]) => {
                Ok("  destination: default\n  gateway: 192.168.1.1\n  interface: en0\n".to_owned())
            }
            _ => Ok(String::new()),
        }
    }
}

#[test]
fn delete_owned_split_route_ignores_narrower_host_route_shadowing() {
    let snap = scratch_snapshot("shadowed");
    let runner = Arc::new(ShadowedHostRouteRunner {
        calls: Mutex::new(Vec::new()),
    });
    let ops = OsRouteDnsOps::with_snapshot_path(runner.clone(), snap.clone());

    ops.rollback("utun7").unwrap();
    let calls = runner.calls.lock().unwrap();
    assert!(calls.iter().any(|(p, a)| {
        p == "/sbin/route" && a == &vec!["-n", "delete", "-net", "8.0.0.0/5", "10.0.0.1"]
    }));
    assert!(
        !calls.iter().any(|(p, a)| p == "/sbin/route"
            && a == &vec!["-n", "delete", "-net", "1.0.0.0/8", "10.0.0.1"])
    );
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}

struct MultiAlloc(AtomicU64);

impl UtunAllocator for MultiAlloc {
    fn allocate(&self, _mtu: u16) -> Result<(OwnedFd, String)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let _peer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok((fd, format!("utun{}", 40 + n)))
    }
}

struct MultiSessionRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl CommandRunner for MultiSessionRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        self.calls.lock().expect("calls").push((
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        ));
        match (program, args) {
            ("/sbin/route", ["-n", "get", "1.1.1.1"]) => {
                // Simulate our own VLAN utun40 being reported so preflight must exclude it.
                Ok("  gateway: 100.64.10.2\n  interface: utun40\n".to_owned())
            }
            ("/sbin/route", ["-n", "get", "-net", cidr]) => {
                let net: IpNet = cidr.parse().unwrap();
                let iface = if cidr.starts_with("192.168.31.") || cidr.starts_with("fd00:10:") {
                    "utun40"
                } else if cidr.starts_with("10.80.") {
                    "utun41"
                } else if cidr.starts_with("1.0.")
                    || cidr.starts_with("2.0.")
                    || cidr.starts_with("4.0.")
                    || cidr.starts_with("8.0.")
                    || cidr.starts_with("16.0.")
                    || cidr.starts_with("32.0.")
                    || cidr.starts_with("64.0.")
                    || cidr.starts_with("128.0.")
                    || cidr.starts_with("0.0.")
                {
                    "utun42"
                } else {
                    "utun99"
                };
                let gw = if iface == "utun42" {
                    "  gateway: 10.0.0.1\n"
                } else {
                    ""
                };
                Ok(format!(
                    "  destination: {}\n  mask: {}\n{gw}  interface: {iface}\n",
                    net.network(),
                    net.netmask()
                ))
            }
            _ => Ok(String::new()),
        }
    }
}

#[test]
fn multi_session_vlan_coexists_with_proxy_and_rolls_back_independently() {
    let snap = scratch_snapshot("multi-vlan");
    let sock = scratch_sock("multi-vlan");
    let listener = UnixListener::bind(&sock).unwrap();
    let alloc: Arc<dyn UtunAllocator> = Arc::new(MultiAlloc(AtomicU64::new(0)));
    let runner = Arc::new(MultiSessionRunner {
        calls: Mutex::new(Vec::new()),
    });
    let registrar = Arc::new(RecordingDnsRegistrar::new());
    let ops: Arc<dyn RouteDnsOps> = Arc::new(OsRouteDnsOps::with_registrar(
        runner.clone(),
        snap.clone(),
        registrar.clone(),
    ));
    let my_uid = unsafe { libc::geteuid() };
    let active: ActiveSessions = Arc::new(Mutex::new(BTreeMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));

    let server_handle = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..5 {
            let (stream, _) = listener.accept().unwrap();
            let alloc = Arc::clone(&alloc);
            let ops = Arc::clone(&ops);
            let active = Arc::clone(&active);
            let next_id = Arc::clone(&next_id);
            workers.push(std::thread::spawn(move || {
                handle_helper_connection_shared(stream, my_uid, alloc, ops, active, next_id)
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    // 1. Open VLAN A alone: must NOT register global DNS, call networksetup, or add split routes.
    let cfg_a = VlanInterfaceConfig {
        vlan_id: "vlan-a".into(),
        mtu: 1380,
        virtual_ipv4: Some(("100.64.10.2".parse().unwrap(), 24)),
        virtual_ipv6: Some(("fd00:10::2".parse().unwrap(), 64)),
    };
    let (vlan_a, _fd_a) =
        TunHelperVlanClient::open(&sock, &cfg_a, vec!["192.168.31.0/24".into()]).unwrap();
    assert_eq!(vlan_a.utun_name(), "utun40");
    assert!(registrar.calls.lock().unwrap().is_empty());
    {
        let calls = runner.calls.lock().unwrap();
        assert!(!calls.iter().any(|(p, _)| p == "/usr/sbin/networksetup"));
        assert!(
            !calls
                .iter()
                .any(|(_, a)| a.iter().any(|s| s == "1.0.0.0/8"))
        );
    }

    // 2. Open VLAN B concurrently.
    let cfg_b = VlanInterfaceConfig {
        vlan_id: "vlan-b".into(),
        mtu: 1380,
        virtual_ipv4: Some(("100.64.20.2".parse().unwrap(), 24)),
        virtual_ipv6: None,
    };
    let (vlan_b, _fd_b) =
        TunHelperVlanClient::open(&sock, &cfg_b, vec!["10.80.0.0/16".into()]).unwrap();
    assert_eq!(vlan_b.utun_name(), "utun41");

    // 3. Open global proxy TUN: preflight must exclude own VLAN utun40.
    let (proxy, _fd_p) = TunHelperClient::open(&sock, 1420, vec![]).unwrap();
    assert_eq!(proxy.utun_name(), "utun42");
    assert!(!registrar.dropped.load(Ordering::SeqCst));

    let detail = TunHelperClient::status_detail(&sock).unwrap();
    assert!(detail.active);
    assert_eq!(detail.utun_name.as_deref(), Some("utun42"));
    assert_eq!(
        detail.active_utun_names(),
        vec!["utun42", "utun40", "utun41"]
    );

    // 4. Sync routes diff-only on VLAN A (same utun40, never reallocates).
    let synced = vlan_a
        .sync_routes(vec!["192.168.31.0/24".into(), "fd00:10::/64".into()])
        .unwrap();
    assert_eq!(synced, vec!["192.168.31.0/24", "fd00:10::/64"]);
    assert_eq!(vlan_a.utun_name(), "utun40");

    // 5. Close VLAN A gracefully: proxy DNS lease stays active, VLAN B stays open.
    vlan_a.close().unwrap();
    assert!(!registrar.dropped.load(Ordering::SeqCst));

    // 6. Abrupt EOF on VLAN B rolls back VLAN B routes while proxy DNS lease remains alive.
    drop(vlan_b);
    let after_b = TunHelperClient::status_detail(&sock).unwrap();
    assert!(after_b.active);
    assert!(!registrar.dropped.load(Ordering::SeqCst));
    assert!(runner.calls.lock().unwrap().iter().any(|(p, a)| {
        p == "/sbin/route"
            && a == &vec![
                "-n",
                "delete",
                "-net",
                "192.168.31.0/24",
                "-interface",
                "utun40",
            ]
    }));
    drop(proxy);
    server_handle.join().unwrap();
    assert!(registrar.dropped.load(Ordering::SeqCst));
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(snap.parent().unwrap());
}
