//! JNI exports and Slint `android_main` entrypoint (compiled only for `target_os = "android"`).

use crate::engine::{ProtectFn, SingleProcessAndroidEngine};
use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject, JString};
use jni::sys::{jboolean, jint, jstring};
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use xp_client::profile::ResourceProfile;
use xp_client_ui::{MainWindow, UiController, UiOptions};

#[unsafe(no_mangle)]
pub extern "C" fn android_main(app: slint::android::AndroidApp) {
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("."));
    let config_path = data_dir.join("config.json");
    let _ = slint::android::init(app);
    let Ok(engine) = SingleProcessAndroidEngine::global(config_path, ResourceProfile::Soft) else {
        return;
    };
    let Ok(win) = MainWindow::new() else {
        return;
    };
    let controller = UiController::new(
        &win,
        engine.session(),
        engine.runtime_handle(),
        None,
        UiOptions {
            show_recovery_banner: engine.is_revoked(),
            recovery_text: "系统已撤销 VPN 授权".to_owned(),
            recovery_action: "重新授权".to_owned(),
            close_to_tray: false,
            hide_dock_icon: false,
            launch_at_login: false,
        },
    );
    controller.refresh_now();
    let weak = win.as_weak();
    let filters = controller.filters();
    engine.attach_ui_observer(Arc::new(move |view| {
        let view = view.clone();
        let weak = weak.clone();
        let filters = Arc::clone(&filters);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                let mut guard = filters.lock().expect("filters");
                xp_client_ui::apply_view_to_window(&w, &view, &mut guard);
            }
        });
    }));
    let _timer = controller.spawn_periodic_refresh();
    let _ = win.run();
    engine.detach_ui_observer();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeInit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    config_path: JString<'_>,
    hard_profile: jboolean,
) {
    let Ok(path_str) = env.get_string(&config_path) else {
        return;
    };
    let profile = if hard_profile != 0 {
        ResourceProfile::Hard
    } else {
        ResourceProfile::Soft
    };
    let _ = SingleProcessAndroidEngine::global(PathBuf::from(String::from(path_str)), profile);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeStartVpn(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    service: JObject<'_>,
    tun_fd: jint,
) -> jboolean {
    let Some(engine) = SingleProcessAndroidEngine::get_global() else {
        return 0;
    };
    if tun_fd < 0 {
        return 0;
    }
    let Ok(jvm) = env.get_java_vm() else {
        return 0;
    };
    let Ok(service_ref): Result<GlobalRef, _> = env.new_global_ref(service) else {
        return 0;
    };
    let protect_fn: ProtectFn = Arc::new(move |raw_fd| {
        let mut attach = jvm
            .attach_current_thread()
            .map_err(|e| io::Error::other(format!("jni attach: {e}")))?;
        let val = attach
            .call_method(&service_ref, "protect", "(I)Z", &[raw_fd.into()])
            .map_err(|e| io::Error::other(format!("VpnService.protect call failed: {e}")))?;
        val.z()
            .map_err(|e| io::Error::other(format!("VpnService.protect return type: {e}")))
    });
    // Safety: Kotlin detached a freshly duped ParcelFileDescriptor for exclusive Rust ownership.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(tun_fd) };
    match engine.start_vpn_with_fd(owned_fd, protect_fn) {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeStopVpn(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.stop_vpn();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeOnRevoke(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.on_vpn_revoked();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeOnNetworkChanged(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.on_network_changed();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeStatusJson(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let payload = SingleProcessAndroidEngine::get_global()
        .map(|e| e.status_json())
        .unwrap_or_else(|| "{}".to_owned());
    env.new_string(payload)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
