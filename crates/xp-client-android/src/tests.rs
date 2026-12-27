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
}
