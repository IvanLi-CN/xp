//! macOS Dock activation policy toggle (`NSApplicationActivationPolicy`).

/// Hides or shows the application icon in the macOS Dock at runtime.
#[cfg(target_os = "macos")]
pub fn set_dock_icon_hidden(hidden: bool) {
    use std::ffi::{CStr, c_void};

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
        let cls = objc_getClass(
            CStr::from_bytes_with_nul(b"NSApplication\0")
                .unwrap()
                .as_ptr(),
        );
        if cls.is_null() {
            return;
        }
        let shared_sel = sel_registerName(
            CStr::from_bytes_with_nul(b"sharedApplication\0")
                .unwrap()
                .as_ptr(),
        );
        let set_policy_sel = sel_registerName(
            CStr::from_bytes_with_nul(b"setActivationPolicy:\0")
                .unwrap()
                .as_ptr(),
        );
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

#[cfg(not(target_os = "macos"))]
pub fn set_dock_icon_hidden(_hidden: bool) {}
