use crate::engine::{AndroidSocketProtector, SingleProcessAndroidEngine};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use xp_client::profile::ResourceProfile;
use xp_transport::SocketProtector;

const MIHOMO_SAMPLE: &str = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
rules:
  - MATCH,HK-01
"#;

fn scratch_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "xp-android-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn dgram_pair() -> (OwnedFd, OwnedFd) {
    let (a, b) = UnixDatagram::pair().expect("unix datagram pair");
    (OwnedFd::from(a), OwnedFd::from(b))
}

#[test]
fn android_socket_protector_fails_closed_when_protect_returns_false() {
    let prot = AndroidSocketProtector::new(Arc::new(|_fd| Ok(false)));
    let err = prot.protect_fd(42, false).expect_err("must fail closed");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    #[cfg(not(unix))]
    {
        let err_none = prot
            .protect_none()
            .expect_err("must fail closed without fd");
        assert_eq!(err_none.kind(), std::io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn activity_destroy_and_recreate_preserves_active_vpn_session() {
    let dir = scratch_dir("lifecycle");
    let engine = SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft)
        .expect("engine");
    engine.runtime_handle().block_on(async {
        engine
            .session()
            .lock()
            .await
            .import_text_or_url(MIHOMO_SAMPLE)
            .await
            .unwrap();
    });

    let (tun_fd, _peer) = dgram_pair();
    engine
        .start_vpn_with_fd(tun_fd, Arc::new(|_fd| Ok(true)))
        .expect("start vpn");
    assert!(engine.is_connected());

    let seen = Arc::new(AtomicUsize::new(0));
    let seen1 = Arc::clone(&seen);
    engine.attach_ui_observer(Arc::new(move |_view| {
        seen1.fetch_add(1, Ordering::SeqCst);
    }));
    // Simulate Activity destroyed/recreated: tunnel remains active in same process.
    engine.detach_ui_observer();
    assert!(engine.is_connected());

    let seen2 = Arc::clone(&seen);
    engine.attach_ui_observer(Arc::new(move |_view| {
        seen2.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(seen.load(Ordering::SeqCst) >= 2);

    // Revoke stops tunnel immediately and reports disconnected.
    engine.on_vpn_revoked();
    assert!(!engine.is_connected());
    assert!(engine.is_revoked());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manifest_enforces_single_default_process_without_vpn_subprocess() {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../android/app/src/main/AndroidManifest.xml");
    let text = std::fs::read_to_string(&manifest_path).expect("read AndroidManifest.xml");
    assert!(text.contains(".MainActivity"));
    assert!(text.contains(".XpVpnService"));
    assert!(text.contains(".XpTileService"));
    assert!(text.contains("android.permission.BIND_VPN_SERVICE"));
    assert!(text.contains("android.permission.BIND_QUICK_SETTINGS_TILE"));
    assert!(
        !text.contains("android:process"),
        "Android components must share the default app process (ADR 0056)"
    );
    assert!(text.contains("android:icon=\"@drawable/ic_launcher\""));
}

#[test]
fn android_hooks_delegate_toggle_recover_reload_and_copy() {
    use crate::AndroidPlatformHooks;
    use crate::engine::HostVpnCallbacks;
    use std::sync::Mutex;
    use xp_client_ui::PlatformHooks;

    let dir = scratch_dir("hooks");
    let engine = Arc::new(
        SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft)
            .expect("engine"),
    );
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let (e1, e2, e3, e4) = (
        Arc::clone(&events),
        Arc::clone(&events),
        Arc::clone(&events),
        Arc::clone(&events),
    );
    engine.set_host_callbacks(HostVpnCallbacks {
        token: 1,
        start_vpn: Arc::new(move || {
            e1.lock().unwrap().push("start".to_owned());
            Ok(())
        }),
        stop_vpn: Arc::new(move || {
            e2.lock().unwrap().push("stop".to_owned());
            Ok(())
        }),
        reload_vpn: Arc::new(move || {
            e3.lock().unwrap().push("reload".to_owned());
            Ok(())
        }),
        copy_text: Arc::new(move |s| {
            e4.lock().unwrap().push(format!("copy:{s}"));
            Ok(())
        }),
    });

    let hooks = AndroidPlatformHooks::new(Arc::clone(&engine));
    hooks.handle_connection_toggle(false).unwrap().unwrap();
    assert!(engine.is_connecting());
    assert!(engine.status_payload().connecting);
    assert!(engine.status_json().contains("\"connecting\":true"));
    engine.on_vpn_permission_denied("未授予 VPN 权限");
    assert!(!engine.is_connecting());
    assert!(!engine.status_payload().connecting);
    assert_eq!(engine.last_error().as_deref(), Some("未授予 VPN 权限"));

    hooks.handle_connection_toggle(true).unwrap().unwrap();
    hooks.on_recover_host_state().unwrap();
    hooks.on_disallowed_apps_changed(false).unwrap();
    hooks.on_disallowed_apps_changed(true).unwrap();
    assert!(hooks.reloads_connected_ingress());
    hooks.on_ingress_config_changed().unwrap();
    hooks
        .on_copy_text("export ALL_PROXY=socks5://127.0.0.1:7890")
        .unwrap();

    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "start",
            "stop",
            "start",
            "reload",
            "reload",
            "copy:export ALL_PROXY=socks5://127.0.0.1:7890",
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn android_engine_honors_persisted_low_memory_hard_profile() {
    let dir = scratch_dir("hard");
    let cfg_path = dir.join("config.json");
    let engine =
        SingleProcessAndroidEngine::new(cfg_path.clone(), ResourceProfile::Soft).expect("engine");
    engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut s = session.lock().await;
        let mut small = s.config().clone();
        small.limits.max_connections = 64;
        small.limits.tcp_buffer_kib = 8;
        small.dns.cache_entries = 256;
        xp_client::store::save(&cfg_path, &small).unwrap();
        *s = xp_client::session::ClientSession::load_or_init(
            cfg_path.clone(),
            ResourceProfile::Soft,
        )
        .unwrap();
        s.set_resource_profile(ResourceProfile::Hard).await.unwrap();
    });
    drop(engine);

    let reloaded = SingleProcessAndroidEngine::new(cfg_path, ResourceProfile::Soft).unwrap();
    reloaded.runtime_handle().block_on(async {
        assert_eq!(
            reloaded.session().lock().await.profile(),
            ResourceProfile::Hard
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_config_quarantines_and_falls_back_to_defaults() {
    let dir = scratch_dir("corrupt");
    let cfg_path = dir.join("config.json");
    std::fs::write(&cfg_path, "{ not valid json").unwrap();

    let engine =
        SingleProcessAndroidEngine::new(cfg_path.clone(), ResourceProfile::Soft).expect("fallback");
    assert!(cfg_path.with_extension("json.corrupt").exists());
    assert!(
        engine
            .last_error()
            .as_deref()
            .is_some_and(|msg| msg.contains("已回退默认配置"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_invoked_on_tokio_worker_with_attached_ui_observer_do_not_panic() {
    use crate::AndroidPlatformHooks;
    use crate::engine::HostVpnCallbacks;
    use xp_client_ui::PlatformHooks;

    let dir = scratch_dir("nested-rt");
    let engine = Arc::new(
        SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft)
            .expect("engine"),
    );
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    engine.attach_ui_observer(Arc::new(move |_view| {
        seen_cb.fetch_add(1, Ordering::SeqCst);
    }));
    engine.set_host_callbacks(HostVpnCallbacks {
        token: 1,
        start_vpn: Arc::new(|| Ok(())),
        stop_vpn: Arc::new(|| Ok(())),
        reload_vpn: Arc::new(|| Ok(())),
        copy_text: Arc::new(|_| Ok(())),
    });

    let hooks = Arc::new(AndroidPlatformHooks::new(Arc::clone(&engine)));
    let handle = engine.runtime_handle();
    let hooks_worker = Arc::clone(&hooks);
    handle
        .block_on(handle.spawn(async move {
            hooks_worker
                .handle_connection_toggle(false)
                .unwrap()
                .unwrap();
            hooks_worker.on_disallowed_apps_changed(true).unwrap();
            hooks_worker.on_recover_host_state().unwrap();
            hooks_worker
                .handle_connection_toggle(true)
                .unwrap()
                .unwrap();
        }))
        .expect("worker task must not panic");

    engine.clear_host_callbacks();
    let hooks_fallback = Arc::clone(&hooks);
    handle
        .block_on(handle.spawn(async move {
            hooks_fallback
                .handle_connection_toggle(true)
                .unwrap()
                .unwrap();
        }))
        .expect("fallback stop_vpn on worker must not panic");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn android_font_fallback_prefers_simplified_chinese_over_traditional_subset() {
    let dir = scratch_dir("fonts-coloros");
    for name in [
        "Roboto-Regular.ttf",
        "SysSans-Hant-Regular.ttf",
        "SysSans-Hans-Regular.ttf",
    ] {
        std::fs::write(dir.join(name), b"").unwrap();
    }
    let resolved = crate::jni_bridge::resolve_android_slint_font_path(&dir).expect("font path");
    assert_eq!(
        resolved,
        format!(
            "{}:{}",
            dir.join("Roboto-Regular.ttf").display(),
            dir.join("SysSans-Hans-Regular.ttf").display()
        )
    );
    assert!(!resolved.contains("SysSans-Hant-Regular.ttf"));
    let _ = std::fs::remove_dir_all(&dir);

    let aosp = scratch_dir("fonts-aosp");
    for name in ["RobotoFlex-Regular.ttf", "NotoSansCJK-Regular.ttc"] {
        std::fs::write(aosp.join(name), b"").unwrap();
    }
    assert_eq!(
        crate::jni_bridge::resolve_android_slint_font_path(&aosp).as_deref(),
        Some(
            format!(
                "{}:{}",
                aosp.join("RobotoFlex-Regular.ttf").display(),
                aosp.join("NotoSansCJK-Regular.ttc").display()
            )
            .as_str()
        )
    );
    let _ = std::fs::remove_dir_all(&aosp);
}

#[test]
fn reserve_local_proxy_port_attaches_loopback_listener_to_vpn_session() {
    let dir = scratch_dir("local-proxy-handoff");
    let engine = SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft)
        .expect("engine");
    engine.runtime_handle().block_on(async {
        engine
            .session()
            .lock()
            .await
            .import_text_or_url(MIHOMO_SAMPLE)
            .await
            .unwrap();
    });

    let configured_port = engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut guard = session.lock().await;
        let port = guard.pick_mixed_listen_port().expect("free port");
        let allow_lan = guard.allow_lan();
        guard
            .apply_mixed_listen_config(port, allow_lan)
            .await
            .expect("set port");
        port
    });
    let port = engine.reserve_local_proxy_port().expect("reserve port");
    assert_eq!(port, configured_port);
    let (tun_fd, _peer) = dgram_pair();
    engine
        .start_vpn_with_fd(tun_fd, Arc::new(|_fd| Ok(true)))
        .expect("start vpn");
    let addr = engine
        .runtime_handle()
        .block_on(async { engine.session().lock().await.active_local_proxy_addr() });
    assert_eq!(
        addr,
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
    );

    engine.stop_vpn();
    let after = engine
        .runtime_handle()
        .block_on(async { engine.session().lock().await.active_local_proxy_addr() });
    assert_eq!(after, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reserve_local_proxy_port_honors_lan_bind_address() {
    let dir = scratch_dir("local-proxy-lan-handoff");
    let engine = SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft)
        .expect("engine");
    engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut guard = session.lock().await;
        guard
            .import_text_or_url(MIHOMO_SAMPLE)
            .await
            .expect("import");
        let port = guard.pick_mixed_listen_port().expect("free port");
        let allow_lan = guard.allow_lan();
        guard
            .apply_mixed_listen_config(port, allow_lan)
            .await
            .expect("set port");
        let port = guard.mixed_listen().port();
        guard
            .apply_mixed_listen_config(port, true)
            .await
            .expect("enable LAN");
    });

    let port = engine.reserve_local_proxy_port().expect("reserve port");
    let (tun_fd, _peer) = dgram_pair();
    engine
        .start_vpn_with_fd(tun_fd, Arc::new(|_fd| Ok(true)))
        .expect("start vpn");
    let addr = engine
        .runtime_handle()
        .block_on(async { engine.session().lock().await.active_local_proxy_addr() });
    assert_eq!(addr, Some(std::net::SocketAddr::from(([0, 0, 0, 0], port))));
    engine.stop_vpn();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_activity_detach_does_not_clear_newer_activity_callbacks() {
    use crate::engine::HostVpnCallbacks;
    let dir = scratch_dir("activity-token");
    let engine =
        SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_new = Arc::clone(&hits);
    engine.set_host_callbacks(HostVpnCallbacks {
        token: 1,
        start_vpn: Arc::new(|| Ok(())),
        stop_vpn: Arc::new(|| Ok(())),
        reload_vpn: Arc::new(|| Ok(())),
        copy_text: Arc::new(|_| Ok(())),
    });
    engine.set_host_callbacks(HostVpnCallbacks {
        token: 2,
        start_vpn: Arc::new(move || {
            hits_new.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        stop_vpn: Arc::new(|| Ok(())),
        reload_vpn: Arc::new(|| Ok(())),
        copy_text: Arc::new(|_| Ok(())),
    });
    // Late onDestroy from old Activity must not wipe the recreated Activity's callbacks.
    engine.clear_host_callbacks_if_token(1);
    engine
        .request_host_start_vpn()
        .expect("newer callback kept");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    engine.clear_host_callbacks_if_token(2);
    assert!(engine.request_host_start_vpn().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_payload_returns_cached_snapshot_without_blocking_on_session_lock() {
    let dir = scratch_dir("nonblock-status");
    let engine =
        SingleProcessAndroidEngine::new(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    let session = engine.session();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let handle = engine.runtime_handle();
    let locker = std::thread::spawn(move || {
        handle.block_on(async move {
            let _guard = session.lock().await;
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
    });
    held_rx.recv().unwrap();
    engine.set_connecting(true);
    let payload = engine.status_payload();
    assert!(payload.connecting);
    assert!(!payload.connected);
    release_tx.send(()).unwrap();
    locker.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn android_vlan_key_overlap_suspension_ipv6_routes_and_mtu_clamping() {
    use xp_client_ui::platform::VlanSubnetHostState;

    let dir = scratch_dir("vlan-host");
    let cfg_path = dir.join("config.json");
    let engine =
        SingleProcessAndroidEngine::new(cfg_path.clone(), ResourceProfile::Soft).expect("engine");

    // 1. Keypair auto-generated on startup and persisted in private config.json.
    let pubkey = engine
        .vlan_host_overlay()
        .peer_public_key
        .expect("auto-generated peer pubkey");
    assert_eq!(pubkey.len(), 43);
    let saved = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("vlan_peer_private_key"));

    let proj = r#"{
        "schema_version": 1,
        "generation": "gen-android-vlan",
        "endpoints": [{
            "id": "ep-hub",
            "name": "hub",
            "node_id": "n1",
            "address": "198.51.100.10:8443",
            "transport": {
                "kind": "hysteria2",
                "server_name": "hub.example.com",
                "auth": "u:p"
            }
        }],
        "policy": { "interval_secs": 86400, "preferred_selected": "ep-hub" },
        "virtual_lans": [
            {
                "cluster_id": "c1",
                "user_id": "u1",
                "vlan_id": "vlan-a",
                "name": "Demo A",
                "virtual_ipv4_cidr": "100.64.99.0/24",
                "virtual_ipv6_cidr": "fd7a:115c:a1e0:99::/64",
                "peer_id": "p1",
                "virtual_ipv4": "100.64.99.3",
                "virtual_ipv6": "fd7a:115c:a1e0:99::3",
                "hub_node_id": "n1",
                "hub_endpoint_ids": ["ep-hub"],
                "exported_subnets": [],
                "remote_subnets": [
                    { "cidr": "192.168.1.0/24", "label": "Home LAN", "peer_id": "p2" },
                    { "cidr": "172.28.50.0/24", "label": "VM Demo", "peer_id": "p2" }
                ],
                "payload_mtu": 1380
            },
            {
                "cluster_id": "c1",
                "user_id": "u1",
                "vlan_id": "vlan-b",
                "name": "Demo B",
                "virtual_ipv4_cidr": "100.64.100.0/24",
                "peer_id": "p3",
                "virtual_ipv4": "100.64.100.3",
                "hub_node_id": "n1",
                "hub_endpoint_ids": ["ep-hub"],
                "exported_subnets": [],
                "remote_subnets": [
                    { "cidr": "172.28.50.0/24", "label": "Dup Demo", "peer_id": "p4" }
                ],
                "payload_mtu": 1400
            }
        ]
    }"#;

    engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut s = session.lock().await;
        s.import_text_or_url(proj).await.expect("import proj");
        s.set_vlan_enabled("vlan-a", true).unwrap();
        s.set_vlan_subnet_mounted("vlan-a", "192.168.1.0/24", true)
            .unwrap();
        s.set_vlan_subnet_mounted("vlan-a", "172.28.50.0/24", true)
            .unwrap();
        s.set_vlan_enabled("vlan-b", true).unwrap();
        s.set_vlan_subnet_mounted("vlan-b", "172.28.50.0/24", true)
            .unwrap();
    });

    // 2. Local physical subnet 192.168.0.0/23 suspends 192.168.1.0/24 while keeping it prioritized.
    engine.on_physical_subnets_changed(r#"["192.168.0.0/23"]"#);
    let overlay = engine.vlan_host_overlay();
    assert_eq!(
        overlay
            .subnet_states
            .get(&("vlan-a".to_owned(), "192.168.1.0/24".to_owned()))
            .copied(),
        Some(VlanSubnetHostState::SuspendedLocalOverlap)
    );
    assert_eq!(
        overlay
            .subnet_states
            .get(&("vlan-a".to_owned(), "172.28.50.0/24".to_owned()))
            .copied(),
        Some(VlanSubnetHostState::Mounted)
    );
    assert_eq!(
        overlay
            .subnet_states
            .get(&("vlan-b".to_owned(), "172.28.50.0/24".to_owned()))
            .copied(),
        Some(VlanSubnetHostState::CrossVlanConflict)
    );

    let priority = engine
        .runtime_handle()
        .block_on(async { engine.session().lock().await.vlan_priority_cidrs() });
    assert!(priority.iter().any(|n| n.to_string() == "192.168.1.0/24"));
    assert!(priority.iter().any(|n| n.to_string() == "172.28.50.0/24"));

    // 3. Attaching single TUN populates vlan_ipv6_routes and clamps effective MTU to 1380.
    let (tun_fd, _peer) = dgram_pair();
    engine
        .start_vpn_with_fd(tun_fd, Arc::new(|_fd| Ok(true)))
        .expect("start vpn with single-tun demux");
    let status = engine.status_payload();
    assert_eq!(status.mtu, 1380);
    assert_eq!(
        status.vlan_ipv6_routes,
        vec!["fd7a:115c:a1e0:99::/64".to_owned()]
    );

    engine.stop_vpn();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn android_vlan_event_loop_unmounts_routes_and_requests_reload_on_unmount() {
    use crate::engine::HostVpnCallbacks;
    use xp_client_ui::platform::VlanSubnetHostState;

    let dir = scratch_dir("vlan-event");
    let cfg_path = dir.join("config.json");
    let engine = SingleProcessAndroidEngine::new(cfg_path, ResourceProfile::Soft).expect("engine");
    let reloads = Arc::new(AtomicUsize::new(0));
    let reloads_cb = Arc::clone(&reloads);
    engine.set_host_callbacks(HostVpnCallbacks {
        token: 1,
        start_vpn: Arc::new(|| Ok(())),
        stop_vpn: Arc::new(|| Ok(())),
        reload_vpn: Arc::new(move || {
            reloads_cb.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        copy_text: Arc::new(|_| Ok(())),
    });

    let proj = r#"{
        "schema_version": 1,
        "generation": "gen-ev-1",
        "endpoints": [{
            "id": "ep-hub",
            "name": "hub",
            "node_id": "n1",
            "address": "198.51.100.10:8443",
            "transport": {
                "kind": "hysteria2",
                "server_name": "hub.example.com",
                "auth": "u:p"
            }
        }],
        "policy": { "interval_secs": 86400, "preferred_selected": "ep-hub" },
        "virtual_lans": [{
            "cluster_id": "c1",
            "user_id": "u1",
            "vlan_id": "vlan-ev",
            "name": "Event VLAN",
            "virtual_ipv4_cidr": "100.64.99.0/24",
            "virtual_ipv6_cidr": "fd7a:115c:a1e0:99::/64",
            "peer_id": "p1",
            "virtual_ipv4": "100.64.99.3",
            "virtual_ipv6": "fd7a:115c:a1e0:99::3",
            "hub_node_id": "n1",
            "hub_endpoint_ids": ["ep-hub"],
            "exported_subnets": [],
            "remote_subnets": [
                { "cidr": "172.28.50.0/24", "label": "VM Demo", "peer_id": "p2" }
            ],
            "payload_mtu": 1280
        }]
    }"#;

    engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut s = session.lock().await;
        s.import_text_or_url(proj).await.expect("import proj");
        s.set_vlan_enabled("vlan-ev", true).unwrap();
        s.set_vlan_subnet_mounted("vlan-ev", "172.28.50.0/24", true)
            .unwrap();
    });

    let (tun_fd, _peer) = dgram_pair();
    engine
        .start_vpn_with_fd(tun_fd, Arc::new(|_fd| Ok(true)))
        .expect("start vpn");
    assert_eq!(engine.status_payload().mtu, 1280);
    assert_eq!(
        engine.vlan_host_overlay().subnet_states[&("vlan-ev".into(), "172.28.50.0/24".into())],
        VlanSubnetHostState::Mounted
    );

    // Emit VlanEvent::RequestUnmount via MissingHubMembership (no manual reconcile call).
    let missing_hub = proj.replace(
        "\"hub_endpoint_ids\": [\"ep-hub\"]",
        "\"hub_endpoint_ids\": []",
    );
    engine.runtime_handle().block_on(async {
        let session = engine.session();
        let mut s = session.lock().await;
        s.import_text_or_url(&missing_hub)
            .await
            .expect("import missing hub");
    });

    engine.runtime_handle().block_on(async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let state = engine
                .vlan_host_overlay()
                .subnet_states
                .get(&("vlan-ev".into(), "172.28.50.0/24".into()))
                .copied();
            if state == Some(VlanSubnetHostState::Unmounted) && reloads.load(Ordering::SeqCst) >= 1
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "event loop did not unmount/reload: state={state:?} reloads={}",
                reloads.load(Ordering::SeqCst)
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });

    let priority = engine
        .runtime_handle()
        .block_on(async { engine.session().lock().await.vlan_priority_cidrs() });
    assert!(priority.is_empty());
    assert!(engine.status_payload().vlan_ipv6_routes.is_empty());
    assert_eq!(engine.status_payload().mtu, 1420);

    engine.stop_vpn();
    let _ = std::fs::remove_dir_all(&dir);
}
