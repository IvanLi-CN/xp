use crate::{MainWindow, UiController, UiOptions};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::Mutex;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;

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

    // Settings, About, and configured Onboard -> Back -> home.
    for screen in ["settings", "about", "onboard"] {
        win.set_active_screen(screen.into());
        assert_eq!(send_back(&win), (true, true), "screen={screen}");
        assert_eq!(win.get_active_screen().as_str(), "home", "screen={screen}");
    }

    // Back on root home stays unhandled so Android finishes Activity normally.
    assert_eq!(send_back(&win), (false, false));
}
