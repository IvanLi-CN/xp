//! macOS Dock activation policy, foreground presentation, and reopen delegate hooks.

use std::sync::Arc;

/// Hides or shows the application icon in the macOS Dock at runtime.
#[cfg(target_os = "macos")]
pub fn set_dock_icon_hidden(hidden: bool) {
    use std::ffi::c_void;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    // NSApplicationActivationPolicyRegular = 0, Accessory = 1.
    let policy: isize = if hidden { 1 } else { 0 };
    unsafe {
        let cls = objc_getClass(c"NSApplication".as_ptr());
        if cls.is_null() {
            return;
        }
        let shared_sel = sel_registerName(c"sharedApplication".as_ptr());
        let set_policy_sel = sel_registerName(c"setActivationPolicy:".as_ptr());
        let msg_shared: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let app = msg_shared(cls, shared_sel);
        if app.is_null() {
            return;
        }
        let msg_set_policy: extern "C" fn(*mut c_void, *mut c_void, isize) -> bool =
            std::mem::transmute(objc_msgSend as *const ());
        let _ = msg_set_policy(app, set_policy_sel, policy);
    }
}

/// Brings the app to the foreground and deminiaturizes/orders front its first window.
#[cfg(target_os = "macos")]
pub fn activate_foreground_app() {
    use std::ffi::c_void;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    unsafe {
        let cls = objc_getClass(c"NSApplication".as_ptr());
        if cls.is_null() {
            return;
        }
        let msg_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_activate: extern "C" fn(*mut c_void, *mut c_void, bool) =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_count: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_at: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_obj: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());

        let app = msg_id(cls, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() {
            return;
        }
        msg_activate(
            app,
            sel_registerName(c"activateIgnoringOtherApps:".as_ptr()),
            true,
        );
        let windows = msg_id(app, sel_registerName(c"windows".as_ptr()));
        if windows.is_null() {
            return;
        }
        if msg_count(windows, sel_registerName(c"count".as_ptr())) == 0 {
            return;
        }
        let first = msg_at(windows, sel_registerName(c"objectAtIndex:".as_ptr()), 0);
        if first.is_null() {
            return;
        }
        msg_obj(
            first,
            sel_registerName(c"deminiaturize:".as_ptr()),
            std::ptr::null_mut(),
        );
        msg_obj(
            first,
            sel_registerName(c"makeKeyAndOrderFront:".as_ptr()),
            std::ptr::null_mut(),
        );
    }
}

#[cfg(target_os = "macos")]
static REOPEN_CALLBACK: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync + 'static>> =
    std::sync::OnceLock::new();
#[cfg(target_os = "macos")]
static PREV_REOPEN_IMP: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_os = "macos")]
extern "C" fn handle_reopen(
    this: *mut std::ffi::c_void,
    cmd: *mut std::ffi::c_void,
    sender: *mut std::ffi::c_void,
    has_visible_windows: i8,
) -> i8 {
    let prev = PREV_REOPEN_IMP.load(std::sync::atomic::Ordering::Acquire);
    if !prev.is_null() {
        let prev_fn: extern "C" fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            i8,
        ) -> i8 = unsafe { std::mem::transmute(prev) };
        let _ = prev_fn(this, cmd, sender, has_visible_windows);
    }
    if let Some(cb) = REOPEN_CALLBACK.get() {
        cb();
    }
    1
}

#[cfg(target_os = "macos")]
fn is_reopen_type_encoding(raw: &str) -> bool {
    let compact: String = raw.chars().filter(|c| !c.is_ascii_digit()).collect();
    matches!(compact.as_str(), "c@:@c" | "B@:@B")
}

/// Hooks `applicationShouldHandleReopen:hasVisibleWindows:` on the active `NSApplicationDelegate`.
#[cfg(target_os = "macos")]
pub fn install_reopen_handler(on_reopen: Arc<dyn Fn() + Send + Sync + 'static>) {
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::atomic::Ordering;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn object_getClass(obj: *mut c_void) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn class_getInstanceMethod(cls: *mut c_void, sel: *mut c_void) -> *mut c_void;
        fn method_getTypeEncoding(method: *mut c_void) -> *const c_char;
        fn method_getNumberOfArguments(method: *mut c_void) -> u32;
        fn method_getImplementation(method: *mut c_void) -> *mut c_void;
        fn class_replaceMethod(
            cls: *mut c_void,
            sel: *mut c_void,
            imp: *mut c_void,
            types: *const c_char,
        ) -> *mut c_void;
        fn class_addMethod(
            cls: *mut c_void,
            sel: *mut c_void,
            imp: *mut c_void,
            types: *const c_char,
        ) -> bool;
        fn objc_msgSend();
    }

    if REOPEN_CALLBACK.set(on_reopen).is_err() {
        return;
    }

    unsafe {
        let app_cls = objc_getClass(c"NSApplication".as_ptr());
        if app_cls.is_null() {
            return;
        }
        let msg_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let app = msg_id(app_cls, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() {
            return;
        }
        let delegate = msg_id(app, sel_registerName(c"delegate".as_ptr()));
        if delegate.is_null() {
            eprintln!("xp-client-macos: NSApplication delegate unavailable; reopen hook skipped");
            return;
        }
        let cls = object_getClass(delegate);
        if cls.is_null() {
            return;
        }
        let sel = sel_registerName(c"applicationShouldHandleReopen:hasVisibleWindows:".as_ptr());
        let imp = handle_reopen as *const () as *mut c_void;
        let existing = class_getInstanceMethod(cls, sel);
        if !existing.is_null() {
            let argc = method_getNumberOfArguments(existing);
            let enc_ptr = method_getTypeEncoding(existing);
            if argc != 4 || enc_ptr.is_null() {
                eprintln!("xp-client-macos: unexpected reopen selector signature; hook skipped");
                return;
            }
            let enc = CStr::from_ptr(enc_ptr).to_string_lossy();
            if !is_reopen_type_encoding(&enc) {
                eprintln!("xp-client-macos: incompatible reopen encoding '{enc}'; hook skipped");
                return;
            }
            let prev = method_getImplementation(existing);
            if !prev.is_null() && prev != imp {
                PREV_REOPEN_IMP.store(prev, Ordering::Release);
            }
            let _ = class_replaceMethod(cls, sel, imp, enc_ptr);
        } else {
            #[cfg(target_arch = "aarch64")]
            let types = c"B@:@B".as_ptr();
            #[cfg(not(target_arch = "aarch64"))]
            let types = c"c@:@c".as_ptr();
            let _ = class_addMethod(cls, sel, imp, types);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_dock_icon_hidden(_hidden: bool) {}

#[cfg(not(target_os = "macos"))]
pub fn activate_foreground_app() {}

#[cfg(not(target_os = "macos"))]
pub fn install_reopen_handler(_on_reopen: Arc<dyn Fn() + Send + Sync + 'static>) {}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::is_reopen_type_encoding;

    #[test]
    fn validates_reopen_selector_encodings() {
        assert!(is_reopen_type_encoding("c28@0:8@16c24"));
        assert!(is_reopen_type_encoding("B28@0:8@16B24"));
        assert!(!is_reopen_type_encoding("v16@0:8"));
    }
}
