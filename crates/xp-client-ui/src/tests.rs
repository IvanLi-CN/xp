use crate::{MainWindow, UiController, UiOptions};
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::Mutex;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;
use xp_test_ports::{free_port, occupy_port};

#[path = "tests_prefs.rs"]
mod prefs;

struct HeadlessPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
}

fn init_headless_platform() -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let _ = slint::platform::set_platform(Box::new(HeadlessPlatform {
        window: window.clone(),
    }));
    window
}

#[derive(Default)]
pub(super) struct ReloadHooks {
    reloads: std::sync::atomic::AtomicUsize,
    disconnects: std::sync::atomic::AtomicUsize,
    connecting: std::sync::atomic::AtomicBool,
    fail_first: std::sync::atomic::AtomicBool,
}

impl crate::PlatformHooks for ReloadHooks {
    fn is_connecting(&self) -> Option<bool> {
        Some(self.connecting.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn reloads_connected_ingress(&self) -> bool {
        true
    }

    fn on_ingress_config_changed(&self) -> anyhow::Result<()> {
        self.reloads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .fail_first
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("reload failed");
        }
        Ok(())
    }

    fn on_before_disconnect(&self) -> anyhow::Result<()> {
        self.disconnects
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

fn scratch_config() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("xp-client-ui-test-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("config.json")
}

fn wait_for(condition: &mut dyn FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !condition() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(condition(), "condition timed out");
}
#[test]
fn about_view_version_and_mihomo_workflow_bind_cleanly() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let sample = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
proxy-groups:
  - name: SelectGroup
    type: select
    proxies:
      - HK-01
      - DIRECT
rules:
  - DOMAIN-SUFFIX,example.com,SelectGroup
  - MATCH,SelectGroup
"#;
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(sample)
            .await
            .expect("import");
    });

    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        None,
        UiOptions {
            show_recovery_banner: true,
            ..UiOptions::default()
        },
    );
    controller.refresh_now();

    assert_eq!(win.get_app_version().as_str(), xp_client::version());
    assert!(win.get_show_recovery_banner());
    assert_eq!(win.get_routing_mode().as_str(), "rule");

    // Navigate to About view (hosts official AboutSlint component) and verify non-empty state.
    win.set_active_screen("about".into());
    assert_eq!(win.get_active_screen().as_str(), "about");

    // Navigate to Rules raw editor and verify snippet insertion + recovery dismiss.
    win.set_active_screen("rules".into());
    win.set_rules_active_tab("raw".into());
    win.invoke_insert_raw_snippet("DOMAIN-SUFFIX,internal.corp,DIRECT".into());
    assert!(
        win.get_raw_rules_text()
            .as_str()
            .contains("DOMAIN-SUFFIX,internal.corp,DIRECT")
    );
    win.invoke_recover_host();
    assert!(!win.get_show_recovery_banner());

    // Cleanup temp directory.
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn unconfigured_cold_start_routes_to_onboard_until_imported() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        None,
        UiOptions::default(),
    );
    controller.refresh_now();
    assert_eq!(win.get_active_screen().as_str(), "onboard");
    assert!(!win.get_has_endpoints());

    let sample = r#"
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
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(sample)
            .await
            .expect("import");
    });
    controller.refresh_now();
    assert!(win.get_has_endpoints());

    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn local_inbound_settings_rows_and_callbacks_update_session() {
    use slint::Model;

    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let sample = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
proxy-groups:
  - name: 🛬 HK-01
    type: select
    proxies:
      - HK-01
rules:
  - MATCH,HK-01
"#;
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(sample)
            .await
            .expect("import");
    });
    let key = rt.block_on(async {
        session
            .lock()
            .await
            .snapshot_view(false)
            .local_inbounds
            .iter()
            .find(|entry| entry.key.starts_with("ap:"))
            .expect("access point entry")
            .key
            .clone()
    });
    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        None,
        UiOptions::default(),
    );
    controller.refresh_now();
    win.set_active_screen("settings".into());

    let find_row = |key: &str| {
        let rows = win.get_local_inbounds();
        (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .find(|item| item.key.as_str() == key)
            .unwrap_or_else(|| panic!("missing row {key}"))
    };
    let rows = win.get_local_inbounds();
    assert_eq!(rows.row_count(), 2);
    assert!(
        (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .all(|item| item.key.starts_with("ap:") || item.key.starts_with("landing:"))
    );
    assert!(
        (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .any(|item| item.label.as_str() == "🛬 HK-01")
    );
    let initial_model = win.get_local_inbounds();
    let initial = find_row(&key);
    assert!(!initial.enabled);
    assert!(initial.port_text.is_empty());
    assert!(!win.get_allow_lan());

    win.show().expect("show settings window");
    slint::platform::update_timers_and_animations();
    win.set_local_inbound_editing_key(key.clone().into());
    win.set_local_inbound_port_draft("12345".into());
    slint::platform::update_timers_and_animations();
    let _ = win
        .window()
        .dispatch_event_with_result(slint::platform::WindowEvent::WindowActiveChanged(true));
    let _ = win
        .window()
        .dispatch_event_with_result(slint::platform::WindowEvent::KeyPressed { text: "9".into() });
    let _ = win
        .window()
        .dispatch_event_with_result(slint::platform::WindowEvent::KeyReleased { text: "9".into() });
    assert!(
        win.get_local_inbound_port_draft().as_str() == "912345",
        "PortEditor must focus its input when opened, draft={:?}",
        win.get_local_inbound_port_draft().as_str()
    );
    win.set_local_inbound_editing_key("".into());
    win.set_local_inbound_port_draft("".into());

    let filters = controller.filters();
    win.set_local_inbound_editing_key(key.clone().into());
    win.set_local_inbound_port_draft("12345".into());
    win.invoke_begin_local_inbound_edit();
    let stale_generation = filters
        .lock()
        .expect("filters")
        .local_inbound_edit_generation;
    win.invoke_begin_local_inbound_edit();
    crate::actions_prefs::finish_local_inbound_edit(
        &win,
        &filters.lock().expect("filters"),
        &key,
        stale_generation,
    );
    assert_eq!(win.get_local_inbound_editing_key().as_str(), key);
    assert_eq!(win.get_local_inbound_port_draft().as_str(), "12345");
    let current_generation = filters
        .lock()
        .expect("filters")
        .local_inbound_edit_generation;
    crate::actions_prefs::finish_local_inbound_edit(
        &win,
        &filters.lock().expect("filters"),
        &key,
        current_generation,
    );
    assert!(win.get_local_inbound_editing_key().is_empty());
    assert!(win.get_local_inbound_port_draft().is_empty());

    win.invoke_toggle_local_inbound(key.clone().into());
    wait_for(&mut || {
        rt.block_on(async {
            session
                .lock()
                .await
                .snapshot_view(false)
                .local_inbounds
                .iter()
                .find(|entry| entry.key == key)
                .is_some_and(|entry| entry.enabled && !entry.port_text.is_empty())
        })
    });
    controller.refresh_now();
    assert_eq!(
        win.get_local_inbounds(),
        initial_model,
        "periodic refresh must reuse the local inbound model to preserve PortEditor focus"
    );
    let enabled_row = find_row(&key);
    assert!(enabled_row.enabled);
    let assigned_port = enabled_row.port_text.to_string();
    assert!(!assigned_port.is_empty());

    win.invoke_randomize_local_inbound_port(key.clone().into());
    wait_for(&mut || {
        rt.block_on(async {
            session
                .lock()
                .await
                .snapshot_view(false)
                .local_inbounds
                .iter()
                .find(|entry| entry.key == key)
                .is_some_and(|entry| entry.port_text != assigned_port)
        })
    });
    controller.refresh_now();
    let randomized_port = find_row(&key).port_text.to_string();
    assert_ne!(randomized_port, assigned_port);

    let edited_port = free_port("127.0.0.1", &[]).to_string();
    win.set_local_inbound_editing_key(key.clone().into());
    win.set_local_inbound_port_draft(edited_port.clone().into());
    win.invoke_save_local_inbound_port(key.clone().into(), edited_port.clone().into());
    wait_for(&mut || {
        rt.block_on(async {
            session
                .lock()
                .await
                .snapshot_view(false)
                .local_inbounds
                .iter()
                .find(|entry| entry.key == key)
                .is_some_and(|entry| entry.port_text == edited_port)
        })
    });
    controller.refresh_now();
    assert_eq!(find_row(&key).port_text.as_str(), edited_port);

    let initial_mixed_port =
        free_port("127.0.0.1", &[edited_port.parse().expect("port")]).to_string();
    win.set_mixed_listen_port_draft(initial_mixed_port.clone().into());
    win.invoke_save_mixed_listen_port(initial_mixed_port.clone().into());
    wait_for(&mut || {
        rt.block_on(async {
            session.lock().await.mixed_listen().port().to_string() == initial_mixed_port
        })
    });
    controller.refresh_now();
    assert_eq!(
        win.get_mixed_listen_port_text().as_str(),
        initial_mixed_port
    );
    assert!(!win.get_allow_lan());
    win.invoke_toggle_lan_sharing();
    wait_for(&mut || rt.block_on(async { session.lock().await.snapshot_view(false).allow_lan }));
    controller.refresh_now();
    assert!(win.get_allow_lan());

    win.invoke_randomize_mixed_listen_port();
    wait_for(&mut || {
        rt.block_on(async {
            session.lock().await.mixed_listen().port().to_string() != initial_mixed_port
        })
    });
    controller.refresh_now();
    let randomized_mixed_port = win.get_mixed_listen_port_text().to_string();
    assert_ne!(randomized_mixed_port, initial_mixed_port);

    let edited_mixed_port = free_port(
        "0.0.0.0",
        &[
            edited_port.parse().expect("port"),
            randomized_mixed_port.parse().expect("port"),
        ],
    )
    .to_string();
    win.set_mixed_listen_port_draft(edited_mixed_port.clone().into());
    win.invoke_save_mixed_listen_port(edited_mixed_port.clone().into());
    wait_for(&mut || {
        rt.block_on(async {
            session.lock().await.mixed_listen().port().to_string() == edited_mixed_port
        })
    });
    controller.refresh_now();
    assert_eq!(win.get_mixed_listen_port_text().as_str(), edited_mixed_port);

    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn connected_mixed_listen_validation_and_lan_toggle_keep_runtime() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let sample = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
proxy-groups:
  - name: 🛬 HK-01
    type: select
    proxies:
      - HK-01
rules:
  - MATCH,HK-01
"#;
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(sample)
            .await
            .expect("import");
    });
    let base_port = free_port("127.0.0.1", &[]);
    rt.block_on(async {
        let mut guard = session.lock().await;
        guard.set_mixed_listen_port(base_port).await.expect("port");
        guard.connect(None).await.expect("connect");
    });
    let hooks: Arc<dyn crate::PlatformHooks> = Arc::new(crate::NoopPlatformHooks);
    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        Some(Arc::clone(&hooks)),
        UiOptions::default(),
    );
    let filters = controller.filters();
    controller.refresh_now();
    assert!(win.get_connected());
    assert_eq!(
        win.get_mixed_listen_port_text().as_str(),
        base_port.to_string()
    );

    let (occupied, occupied_port) = occupy_port("127.0.0.1", &[base_port]);
    let err = rt
        .block_on(crate::actions_prefs::apply_mixed_listen_change(
            &session,
            &hooks,
            Some(&filters),
            crate::actions_prefs::MixedListenChange::SetPort(occupied_port),
        ))
        .expect_err("occupied port must be rejected");
    assert!(err.to_string().contains("unavailable"), "{err:#}");
    assert!(rt.block_on(async { session.lock().await.is_connected() }));
    assert_eq!(
        rt.block_on(async { session.lock().await.mixed_listen().port() }),
        base_port
    );

    rt.block_on(crate::actions_prefs::apply_mixed_listen_change(
        &session,
        &hooks,
        Some(&filters),
        crate::actions_prefs::MixedListenChange::SetPort(base_port),
    ))
    .expect("unchanged port must be a no-op");
    assert!(rt.block_on(async { session.lock().await.is_connected() }));

    win.invoke_toggle_lan_sharing();
    wait_for(&mut || {
        rt.block_on(async {
            let guard = session.lock().await;
            guard.allow_lan()
                && guard.is_connected()
                && guard
                    .active_local_proxy_addr()
                    .is_some_and(|addr| addr.ip().is_unspecified() && addr.port() == base_port)
        })
    });
    controller.refresh_now();
    assert!(win.get_allow_lan());
    assert!(win.get_connected());
    assert!(
        win.get_mixed_listen_status_text()
            .as_str()
            .contains(&format!("0.0.0.0:{base_port}"))
    );

    let reload_hooks = Arc::new(ReloadHooks::default());
    reload_hooks
        .connecting
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let reload_dyn: Arc<dyn crate::PlatformHooks> = reload_hooks.clone();
    rt.block_on(crate::actions_prefs::apply_mixed_listen_change(
        &session,
        &reload_dyn,
        Some(&filters),
        crate::actions_prefs::MixedListenChange::ToggleAllowLan,
    ))
    .expect("host-owned reload must not disconnect");
    assert_eq!(
        reload_hooks
            .reloads
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        reload_hooks
            .disconnects
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(rt.block_on(async {
        let guard = session.lock().await;
        guard.is_connected() && !guard.allow_lan()
    }));
    assert!(filters.lock().expect("filters").connecting);

    let mut stale_view = rt.block_on(async { session.lock().await.snapshot_view(false) });
    stale_view.connecting = false;
    let dispatched_connecting = crate::actions::dispatch_view(
        win.as_weak(),
        crate::actions::empty_tray_slot(),
        Arc::clone(&filters),
        stale_view,
    );
    assert!(
        dispatched_connecting,
        "unrelated snapshots must not clear host connecting state"
    );

    rt.block_on(async { session.lock().await.disconnect().await });
    drop(occupied);
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(not(target_os = "android"))]
#[allow(dead_code, unused_imports, clippy::all)]
mod android_slint {
    include!(concat!(env!("OUT_DIR"), "/alt_platform_check.rs"));
}

#[cfg(not(target_os = "android"))]
#[test]
fn android_back_key_navigates_subpages_without_exiting_until_root() {
    use slint::platform::{Key, WindowEvent, WindowEventDispatchResult};
    use slint::{ComponentHandle, SharedString};

    let _sw = init_headless_platform();
    let win = android_slint::MainWindow::new().expect("create android main window");
    win.window()
        .dispatch_event_with_result(WindowEvent::WindowActiveChanged(true))
        .expect("activate window");

    let send_back = |w: &android_slint::MainWindow| {
        let key: SharedString = Key::Back.into();
        let pressed = w
            .window()
            .dispatch_event_with_result(WindowEvent::KeyPressed { text: key.clone() })
            .expect("key pressed");
        let released = w
            .window()
            .dispatch_event_with_result(WindowEvent::KeyReleased { text: key })
            .expect("key released");
        (
            matches!(pressed, WindowEventDispatchResult::Accepted),
            matches!(released, WindowEventDispatchResult::Accepted),
        )
    };

    // Unconfigured onboard exits to Android launcher.
    win.set_has_endpoints(false);
    win.set_active_screen("onboard".into());
    assert_eq!(send_back(&win), (false, false));

    // Configured home exits to Android launcher.
    win.set_has_endpoints(true);
    win.set_active_screen("home".into());
    assert_eq!(send_back(&win), (false, false));

    // Groups -> Back -> home (both press and release consumed).
    win.set_active_screen("groups".into());
    assert_eq!(send_back(&win), (true, true));
    assert_eq!(win.get_active_screen().as_str(), "home");

    // Rules (after tab switch that may unmount focused TextInput) -> Back -> home.
    win.set_active_screen("rules".into());
    win.set_rules_active_tab("raw".into());
    win.set_rules_active_tab("chain".into());
    assert_eq!(send_back(&win), (true, true));
    assert_eq!(win.get_active_screen().as_str(), "home");

    // Settings, About, Virtual LANs, and configured Onboard -> Back -> home.
    for screen in ["settings", "vlans", "about", "onboard"] {
        win.set_active_screen(screen.into());
        assert_eq!(send_back(&win), (true, true), "screen={screen}");
        assert_eq!(win.get_active_screen().as_str(), "home", "screen={screen}");
    }

    // Back on root home stays unhandled so Android finishes Activity normally.
    assert_eq!(send_back(&win), (false, false));
}

#[test]
fn hidden_groups_toggle_and_dynamic_lock_callbacks_work() {
    use slint::Model;

    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let sample = r#"
mode: rule
proxies:
  - name: US-A
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
  - name: US-B
    type: ss
    server: 198.51.100.11
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AwMDAwMDAwMDAwMDAwMDAw=="
proxy-groups:
  - name: Main
    type: select
    proxies:
      - HiddenFB
  - name: HiddenFB
    type: fallback
    hidden: true
    proxies:
      - US-A
      - US-B
rules:
  - MATCH,Main
"#;
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(sample)
            .await
            .expect("import");
    });

    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        None,
        UiOptions::default(),
    );
    controller.refresh_now();

    assert_eq!(win.get_hidden_group_count(), 1);
    assert!(!win.get_show_hidden_groups());
    assert_eq!(win.get_groups().row_count(), 2);

    // Reveal hidden groups directly through the filter and refresh synchronously.
    controller
        .filters()
        .lock()
        .expect("filters")
        .show_hidden_groups = true;
    controller.refresh_now();
    let groups = win.get_groups();
    assert_eq!(groups.row_count(), 3);
    let hidden_fb = groups.row_data(1).expect("HiddenFB in natural order");
    assert_eq!(hidden_fb.name.as_str(), "HiddenFB");
    assert!(hidden_fb.hidden);
    assert!(!hidden_fb.locked);

    // Lock onto US-B via session API and confirm UI reflects lock and dry-run status.
    rt.block_on(async {
        session
            .lock()
            .await
            .lock_group_member("HiddenFB", "US-B")
            .await
            .expect("lock");
    });
    controller.refresh_now();
    let locked_fb = win.get_groups().row_data(1).expect("locked HiddenFB");
    assert!(locked_fb.locked);
    assert!(locked_fb.dry_run_text.as_str().contains("US-A"));

    // Unlock and verify lock clears cleanly.
    rt.block_on(async {
        session
            .lock()
            .await
            .unlock_group("HiddenFB")
            .await
            .expect("unlock");
    });
    controller.refresh_now();
    let unlocked_fb = win.get_groups().row_data(1).expect("unlocked HiddenFB");
    assert!(!unlocked_fb.locked);
    assert!(unlocked_fb.dry_run_text.is_empty());

    // Invoke UI toggle/lock/unlock callbacks to confirm they wire without panicking.
    win.invoke_toggle_hidden_groups();
    win.invoke_lock_group_current("HiddenFB".into());
    win.invoke_unlock_group("HiddenFB".into());

    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn virtual_lan_view_handles_conflict_swap_key_error_and_overlap_badge() {
    use crate::platform::{PlatformHooks, VlanHostOverlay, VlanSubnetHostState};
    use slint::Model;
    use std::collections::BTreeMap;

    struct StubVlanHooks(VlanHostOverlay);
    impl PlatformHooks for StubVlanHooks {
        fn vlan_host_overlay(&self) -> VlanHostOverlay {
            self.0.clone()
        }
    }

    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let mut sess =
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session");
    let ep_json = r#"{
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
                "virtual_ipv4_cidr": "100.64.10.0/24",
                "peer_id": "p1",
                "virtual_ipv4": "100.64.10.2",
                "hub_node_id": "node-1",
                "hub_endpoint_ids": ["ep-hy2"],
                "exported_subnets": [],
                "remote_subnets": [
                    { "cidr": "192.168.1.0/24", "label": "Home LAN", "peer_id": "p2" }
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
                    { "cidr": "192.168.1.0/24", "label": "Office LAN", "peer_id": "p4" }
                ],
                "payload_mtu": 1380
            }
        ]
    }"#;
    rt.block_on(async {
        sess.import_text_or_url(ep_json)
            .await
            .expect("import projection");
    });
    sess.set_vlan_enabled("vlan-a", true).unwrap();
    sess.set_vlan_subnet_mounted("vlan-a", "192.168.1.0/24", true)
        .unwrap();
    sess.set_vlan_enabled("vlan-b", true).unwrap();
    let session = Arc::new(Mutex::new(sess));

    let mut subnet_states = BTreeMap::new();
    subnet_states.insert(
        ("vlan-a".to_owned(), "192.168.1.0/24".to_owned()),
        VlanSubnetHostState::SuspendedLocalOverlap,
    );
    let hooks = Arc::new(StubVlanHooks(VlanHostOverlay {
        peer_public_key: Some("test-pubkey-43-chars".to_owned()),
        key_error: Some("Keychain locked".to_owned()),
        subnet_states,
        vlan_errors: BTreeMap::new(),
    }));

    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        Some(hooks),
        UiOptions::default(),
    );
    controller.refresh_now();
    assert_eq!(win.get_vlan_peer_pubkey().as_str(), "test-pubkey-43-chars");
    assert_eq!(win.get_vlan_key_error().as_str(), "Keychain locked");
    let vlans = win.get_vlans();
    assert_eq!(vlans.row_count(), 2);
    let vlan_a = vlans.row_data(0).unwrap();
    assert_eq!(
        vlan_a.subnets.row_data(1).unwrap().state_badge.as_str(),
        "本地重叠已避让"
    );

    // Toggling overlapping subnet on vlan-b must intercept and stage a pending conflict.
    win.invoke_toggle_vlan_subnet("vlan-b".into(), "192.168.1.0/24".into());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while controller
        .filters()
        .lock()
        .unwrap()
        .pending_vlan_conflict
        .is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        controller
            .filters()
            .lock()
            .unwrap()
            .pending_vlan_conflict
            .is_some()
    );
    assert!(rt.block_on(async {
        session
            .lock()
            .await
            .config()
            .vlan_subnet_mounted("vlan-a", "192.168.1.0/24")
    }));

    // Confirming swaps atomically: vlan-a unmounted, vlan-b mounted.
    win.invoke_confirm_vlan_conflict();
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while rt.block_on(async {
        !session
            .lock()
            .await
            .config()
            .vlan_subnet_mounted("vlan-b", "192.168.1.0/24")
    }) && std::time::Instant::now() < deadline2
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    rt.block_on(async {
        let guard = session.lock().await;
        assert!(
            !guard
                .config()
                .vlan_subnet_mounted("vlan-a", "192.168.1.0/24")
        );
        assert!(
            guard
                .config()
                .vlan_subnet_mounted("vlan-b", "192.168.1.0/24")
        );
    });

    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}
