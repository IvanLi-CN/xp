//! JNI exports (host-compiled on all targets) and Android Slint `android_main`.

use crate::engine::{HostVpnCallbacks, ProtectFn, SingleProcessAndroidEngine};
use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject, JString};
use jni::sys::{jboolean, jint, jstring};
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use xp_client::profile::ResourceProfile;

static ATTACHED_ACTIVITY: Mutex<Option<(u64, GlobalRef)>> = Mutex::new(None);
static NEXT_ACTIVITY_TOKEN: AtomicU64 = AtomicU64::new(1);

pub const LATIN_FONT_CANDIDATES: &[&str] = &[
    "Roboto-Regular.ttf",
    "RobotoFlex-Regular.ttf",
    "RobotoStatic-Regular.ttf",
    "DroidSans.ttf",
];

pub const CJK_HANS_FONT_CANDIDATES: &[&str] = &[
    "SysSans-Hans-Regular.ttf",
    "MiSansVF.ttf",
    "MiSans-Regular.ttf",
    "HarmonyOS_Sans_SC_Regular.ttf",
    "NotoSansCJK-Regular.ttc",
    "NotoSansSC-Regular.otf",
    "DroidSansFallback.ttf",
];

/// Mirrors `NativeBridge.configureSlintFontPath()` so fontique picks a Simplified-Chinese /
/// Pan-CJK font ahead of OEM `zh-Hant`-only subsets (e.g. ColorOS `SysSans-Hant-Regular.ttf`).
pub fn resolve_android_slint_font_path(fonts_dir: &Path) -> Option<String> {
    let pick = |candidates: &[&str]| {
        candidates
            .iter()
            .map(|name| fonts_dir.join(name))
            .find(|path| path.is_file())
            .map(|path| path.to_string_lossy().into_owned())
    };
    let cjk = pick(CJK_HANS_FONT_CANDIDATES)?;
    let mut parts = Vec::with_capacity(2);
    if let Some(latin) = pick(LATIN_FONT_CANDIDATES) {
        parts.push(latin);
    }
    parts.push(cjk);
    Some(parts.join(":"))
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn android_main(app: slint::android::AndroidApp) {
    use crate::AndroidPlatformHooks;
    use slint::ComponentHandle;
    use xp_client_ui::{MainWindow, UiController, UiOptions};

    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = xp_client::client_log::init_log_file(
        data_dir.join("xp-client.log"),
        xp_client::client_log::DEFAULT_MAX_LOG_BYTES,
    );
    let config_path = data_dir.join("config.json");
    let _ = slint::android::init(app);
    let Ok(engine) = SingleProcessAndroidEngine::global(config_path, ResourceProfile::Soft) else {
        return;
    };
    let Ok(win) = MainWindow::new() else {
        return;
    };
    let hooks = Arc::new(AndroidPlatformHooks::new(Arc::clone(&engine)));
    let controller = UiController::new(
        &win,
        engine.session(),
        engine.runtime_handle(),
        Some(hooks),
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
    if config_path.is_null() {
        return;
    }
    let Ok(path_str) = env.get_string(&config_path) else {
        return;
    };
    let profile = if hard_profile != 0 {
        ResourceProfile::Hard
    } else {
        ResourceProfile::Soft
    };
    let cfg_path = PathBuf::from(String::from(path_str));
    if let Some(dir) = cfg_path.parent()
        && !dir.as_os_str().is_empty()
    {
        let _ = xp_client::client_log::init_log_file(
            dir.join("xp-client.log"),
            xp_client::client_log::DEFAULT_MAX_LOG_BYTES,
        );
    }
    let _ = SingleProcessAndroidEngine::global(cfg_path, profile);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeAttachActivity(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity: JObject<'_>,
) {
    if activity.is_null() {
        return;
    }
    let Some(engine) = SingleProcessAndroidEngine::get_global() else {
        return;
    };
    let Ok(jvm) = env.get_java_vm() else {
        return;
    };
    let Ok(activity_ref): Result<GlobalRef, _> = env.new_global_ref(activity) else {
        return;
    };
    let token = NEXT_ACTIVITY_TOKEN.fetch_add(1, Ordering::Relaxed);
    *ATTACHED_ACTIVITY.lock().expect("attached_activity") = Some((token, activity_ref.clone()));
    let jvm = Arc::new(jvm);
    let start_vpn = {
        let jvm = Arc::clone(&jvm);
        let act = activity_ref.clone();
        Arc::new(move || call_void_method(&jvm, &act, "requestStartVpnFromUi"))
    };
    let stop_vpn = {
        let jvm = Arc::clone(&jvm);
        let act = activity_ref.clone();
        Arc::new(move || call_void_method(&jvm, &act, "requestStopVpnFromUi"))
    };
    let reload_vpn = {
        let jvm = Arc::clone(&jvm);
        let act = activity_ref.clone();
        Arc::new(move || call_void_method(&jvm, &act, "requestReloadVpnFromUi"))
    };
    let copy_text = {
        let jvm = Arc::clone(&jvm);
        let act = activity_ref;
        Arc::new(move |text: &str| call_string_method(&jvm, &act, "copyTextToClipboard", text))
    };
    engine.set_host_callbacks(HostVpnCallbacks {
        token,
        start_vpn,
        stop_vpn,
        reload_vpn,
        copy_text,
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeDetachActivity(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity: JObject<'_>,
) {
    if activity.is_null() {
        return;
    }
    let matched_token = {
        let mut attached = ATTACHED_ACTIVITY.lock().expect("attached_activity");
        let is_same = attached
            .as_ref()
            .is_some_and(|(_, stored)| env.is_same_object(stored, &activity).unwrap_or(false));
        if is_same {
            attached.take().map(|(token, _)| token)
        } else {
            None
        }
    };
    if let Some(token) = matched_token
        && let Some(engine) = SingleProcessAndroidEngine::get_global()
    {
        engine.clear_host_callbacks_if_token(token);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeOnVpnPermissionDenied(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    message: JString<'_>,
) {
    let text = if message.is_null() {
        "未授予 VPN 权限".to_owned()
    } else {
        env.get_string(&message)
            .map(String::from)
            .unwrap_or_else(|_| "未授予 VPN 权限".to_owned())
    };
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.on_vpn_permission_denied(&text);
    }
}

fn call_void_method(
    jvm: &Arc<jni::JavaVM>,
    target: &GlobalRef,
    method: &str,
) -> anyhow::Result<()> {
    let mut attach = jvm
        .attach_current_thread()
        .map_err(|e| anyhow::anyhow!("jni attach: {e}"))?;
    attach
        .with_local_frame(8, |env| {
            let res = env.call_method(target, method, "()V", &[]);
            if res.is_err() {
                clear_pending_exception(env);
            }
            res.map(|_| ())
        })
        .map_err(|e| anyhow::anyhow!("MainActivity.{method} failed: {e}"))
}

fn call_string_method(
    jvm: &Arc<jni::JavaVM>,
    target: &GlobalRef,
    method: &str,
    arg: &str,
) -> anyhow::Result<()> {
    let mut attach = jvm
        .attach_current_thread()
        .map_err(|e| anyhow::anyhow!("jni attach: {e}"))?;
    attach
        .with_local_frame(8, |env| {
            let j_text = match env.new_string(arg) {
                Ok(s) => s,
                Err(err) => {
                    clear_pending_exception(env);
                    return Err(err);
                }
            };
            let res = env.call_method(target, method, "(Ljava/lang/String;)V", &[(&j_text).into()]);
            if res.is_err() {
                clear_pending_exception(env);
            }
            res.map(|_| ())
        })
        .map_err(|e| anyhow::anyhow!("MainActivity.{method} failed: {e}"))
}

fn clear_pending_exception(env: &mut JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeReserveLocalProxyPort(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jint {
    let Some(engine) = SingleProcessAndroidEngine::get_global() else {
        return 0;
    };
    match engine.reserve_local_proxy_port() {
        Ok(port) => jint::from(port),
        Err(err) => {
            eprintln!("xp-client-android reserve_local_proxy_port failed: {err:#}");
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeSetConnecting(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    connecting: jboolean,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.set_connecting(connecting != 0);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeMarkRevoked(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.mark_revoked();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeReleaseReservedProxyPort(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.release_reserved_local_proxy();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeStartVpn(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    service: JObject<'_>,
    tun_fd: jint,
) -> jboolean {
    if tun_fd < 0 {
        return 0;
    }
    // Safety: take ownership immediately so every early return closes the detached dupFd.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(tun_fd) };
    if service.is_null() {
        return 0;
    }
    let Some(engine) = SingleProcessAndroidEngine::get_global() else {
        return 0;
    };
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
        attach
            .with_local_frame(8, |env| {
                let val = env.call_method(&service_ref, "protect", "(I)Z", &[raw_fd.into()]);
                if val.is_err() {
                    clear_pending_exception(env);
                }
                val?.z()
            })
            .map_err(|e| io::Error::other(format!("VpnService.protect call failed: {e}")))
    });
    match engine.start_vpn_with_fd(owned_fd, protect_fn) {
        Ok(()) => 1,
        Err(err) => {
            eprintln!("xp-client-android start_vpn_with_fd failed: {err:#}");
            0
        }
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
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeOnPhysicalSubnetsChanged(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    cidrs_json: JString<'_>,
) {
    if cidrs_json.is_null() {
        return;
    }
    let Ok(raw) = env.get_string(&cidrs_json) else {
        return;
    };
    if let Some(engine) = SingleProcessAndroidEngine::get_global() {
        engine.on_physical_subnets_changed(&String::from(raw));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_cc_ivanli_xp_client_NativeBridge_nativeStatusJson(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let payload = SingleProcessAndroidEngine::get_global()
        .map(|e| e.status_json())
        .unwrap_or_else(|| "{}".to_owned());
    match env.new_string(payload) {
        Ok(s) => s.into_raw(),
        Err(_) => {
            clear_pending_exception(&mut env);
            env.new_string("{}")
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut())
        }
    }
}
