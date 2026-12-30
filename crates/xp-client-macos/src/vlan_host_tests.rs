use super::*;
use crate::tun_helper::{RouteDnsOps, UtunAllocator, run_helper_server};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use xp_client::config::ClientConfig;
use xp_client::profile::ResourceProfile;

struct TestAlloc(AtomicU64);

impl UtunAllocator for TestAlloc {
    fn allocate(&self, _mtu: u16) -> Result<(OwnedFd, String)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let _peer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok((fd, format!("utun{}", 70 + n)))
    }
}

#[derive(Default)]
struct RecordingOps {
    events: Mutex<Vec<String>>,
}

impl RouteDnsOps for RecordingOps {
    fn apply(
        &self,
        _utun_name: &str,
        _mtu: u16,
        _bypass_ips: &[IpAddr],
        _own_utuns: &[String],
    ) -> Result<()> {
        Ok(())
    }

    fn rollback(&self, _utun_name: &str) -> Result<()> {
        Ok(())
    }

    fn apply_vlan(
        &self,
        utun_name: &str,
        cfg: &VlanInterfaceConfig,
        routes: &[IpNet],
    ) -> Result<()> {
        let list: Vec<String> = routes.iter().map(ToString::to_string).collect();
        self.events.lock().unwrap().push(format!(
            "open:{}:{}:{}",
            cfg.vlan_id,
            utun_name,
            list.join(",")
        ));
        Ok(())
    }

    fn sync_vlan_routes(
        &self,
        utun_name: &str,
        current: &[IpNet],
        desired: &[IpNet],
        _virtual_ipv6_net: Option<IpNet>,
    ) -> Result<Vec<IpNet>> {
        let cur: Vec<String> = current.iter().map(ToString::to_string).collect();
        let des: Vec<String> = desired.iter().map(ToString::to_string).collect();
        self.events.lock().unwrap().push(format!(
            "sync:{utun_name}:{}->{}",
            cur.join(","),
            des.join(",")
        ));
        Ok(desired.to_vec())
    }

    fn rollback_vlan(&self, utun_name: &str, owned: &[IpNet]) -> Result<()> {
        let list: Vec<String> = owned.iter().map(ToString::to_string).collect();
        self.events
            .lock()
            .unwrap()
            .push(format!("close:{utun_name}:{}", list.join(",")));
        Ok(())
    }
}

struct FakeUplinkRunner;

impl CommandRunner for FakeUplinkRunner {
    fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
        match args {
            ["-n", "get", "default"] => Ok("  gateway: 192.168.1.1\n  interface: lo0\n".to_owned()),
            _ => Ok(String::new()),
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("xp-vlan-host-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn host_reconcile_handles_dual_vlan_overlap_tun_and_atomic_swap() {
    let dir = temp_dir("reconcile");
    let sock = dir.join("helper.sock");
    let snap = dir.join("proxy-snapshot.json");
    let ops = Arc::new(RecordingOps::default());
    let sock_srv = sock.clone();
    let ops_srv = Arc::clone(&ops);
    std::thread::spawn(move || {
        let uid = unsafe { libc::geteuid() };
        let _ = run_helper_server(
            &sock_srv,
            uid,
            Arc::new(TestAlloc(AtomicU64::new(0))),
            ops_srv,
        );
    });
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !sock.exists() && std::time::Instant::now() < wait {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let subnets = Arc::new(Mutex::new(Vec::<IpNet>::new()));
    let subnets_fn = Arc::clone(&subnets);
    let proxy_mgr = Arc::new(MacosSystemProxyManager::new(
        snap,
        Arc::new(FakeUplinkRunner),
    ));
    let host = MacosVlanHost::with_providers(
        sock,
        proxy_mgr,
        false,
        Arc::new(FakeUplinkRunner),
        Arc::new(move || subnets_fn.lock().unwrap().clone()),
        tokio::runtime::Handle::current(),
    );

    let cfg_path = dir.join("config.json");
    let mut sess = ClientSession::load_or_init(cfg_path, ResourceProfile::Soft).unwrap();
    host.init_peer_key(&mut sess, true).unwrap();
    let proj = serde_json::json!({
        "schema_version": 1,
        "generation": "0000000000000000000000000000000000000000000000000000000000000000",
        "endpoints": [{
            "id": "ep-hy2",
            "name": "hy2",
            "node_id": "node-1",
            "address": "198.51.100.1:8443",
            "transport": {
                "kind": "hysteria2",
                "server_name": "edge.example.com",
                "auth": "u:p"
            }
        }],
        "policy": {
            "interval_secs": 86400,
            "preferred_selected": "ep-hy2",
            "names": {}
        },
        "virtual_lans": [
            {
                "cluster_id": "c1",
                "user_id": "u1",
                "vlan_id": "vlan-a",
                "name": "Home",
                "virtual_ipv4_cidr": "10.0.0.0/24",
                "peer_id": "p1",
                "virtual_ipv4": "10.0.0.2",
                "hub_node_id": "node-1",
                "hub_endpoint_ids": ["ep-hy2"],
                "exported_subnets": [],
                "remote_subnets": [
                    { "cidr": "192.168.31.0/24", "label": "Home LAN", "peer_id": "p2" }
                ],
                "payload_mtu": 1380
            },
            {
                "cluster_id": "c1",
                "user_id": "u1",
                "vlan_id": "vlan-b",
                "name": "Office",
                "virtual_ipv4_cidr": "100.64.20.0/24",
                "peer_id": "p3",
                "virtual_ipv4": "100.64.20.2",
                "hub_node_id": "node-1",
                "hub_endpoint_ids": ["ep-hy2"],
                "exported_subnets": [],
                "remote_subnets": [
                    { "cidr": "192.168.31.0/24", "label": "Office LAN", "peer_id": "p4" }
                ],
                "payload_mtu": 1380
            }
        ]
    });
    let _: ClientConfig = sess.config().clone();
    sess.import_text_or_url(&proj.to_string()).await.unwrap();
    sess.set_vlan_enabled("vlan-a", true).unwrap();
    sess.set_vlan_subnet_mounted("vlan-a", "192.168.31.0/24", true)
        .unwrap();
    sess.set_vlan_enabled("vlan-b", true).unwrap();

    // 1. Open both VLANs concurrently.
    host.reconcile(&mut sess).unwrap();
    let utuns = host.active_utun_names();
    assert_eq!(utuns.len(), 2);
    assert!(utuns.contains(&"utun70".to_owned()) && utuns.contains(&"utun71".to_owned()));

    // 2. Enable global TUN: `10.0.0.0/24` overlaps `10.0.0.0/30` and suspends without closing utun.
    host.set_global_tun_active(&mut sess, true).unwrap();
    assert!(
        host.current_bypass_domains()
            .contains(&"10.0.0.0/24".to_owned())
    );
    assert_eq!(host.active_utun_names().len(), 2);
    assert_eq!(
        host.overlay().subnet_states[&("vlan-a".into(), "10.0.0.0/24".into())],
        xp_client_ui::platform::VlanSubnetHostState::SuspendedLocalOverlap
    );

    // 3. Join local 192.168.31.0/24 Wi-Fi: route suspended, kept in bypass_domains.
    *subnets.lock().unwrap() = vec!["192.168.31.0/24".parse().unwrap()];
    assert!(host.refresh_physical_subnets(&mut sess).unwrap());
    assert!(
        host.current_bypass_domains()
            .contains(&"192.168.31.0/24".to_owned())
    );

    // 4. Leave Wi-Fi and disable global TUN: both routes restore on the SAME utun70.
    *subnets.lock().unwrap() = Vec::new();
    host.set_global_tun_active(&mut sess, false).unwrap();
    assert_eq!(host.active_utun_names(), vec!["utun70", "utun71"]);

    // 5. Atomic cross-VLAN swap: delete from utun70 strictly BEFORE add on utun71.
    ops.events.lock().unwrap().clear();
    sess.swap_vlan_subnet_mount(
        "vlan-b",
        "192.168.31.0/24",
        &[("vlan-a".into(), "192.168.31.0/24".into())],
    )
    .unwrap();
    host.reconcile(&mut sess).unwrap();
    let events = ops.events.lock().unwrap().clone();
    let del_pos = events
        .iter()
        .position(|e| e.starts_with("sync:utun70:") && !e.ends_with("192.168.31.0/24"))
        .expect("must delete from utun70");
    let add_pos = events
        .iter()
        .position(|e| e.starts_with("sync:utun71:") && e.contains("192.168.31.0/24"))
        .expect("must add to utun71");
    assert!(del_pos < add_pos, "events={events:?}");

    host.shutdown_all(&mut sess);
    sess.vlan_manager().shutdown().await;
    assert!(!host.has_active_vlans());
    let _ = std::fs::remove_dir_all(&dir);
}
