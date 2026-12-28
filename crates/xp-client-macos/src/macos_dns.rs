//! Unscoped temporary catch-all DNS registration backed by macOS `SCDynamicStore`.
//!
//! Publishing a temporary key under `State:/Network/Service/<id>/DNS` keeps `mDNSResponder`
//! from scoping queries to the physical `Wi-Fi` (`en0`) service and guarantees automatic
//! removal when the owning helper process closes the session or exits.

use anyhow::Result;

/// Registers a temporary catch-all DNS resolver; dropping the returned lease removes it.
pub trait TemporaryDnsRegistrar: Send + Sync + 'static {
    fn register(&self, utun_name: &str, servers: &[&str]) -> Result<Box<dyn Send>>;
}

#[cfg(target_os = "macos")]
pub use macos_impl::ScDynamicStoreDnsRegistrar;

#[cfg(not(target_os = "macos"))]
#[derive(Debug, Default)]
pub struct ScDynamicStoreDnsRegistrar;

#[cfg(not(target_os = "macos"))]
impl TemporaryDnsRegistrar for ScDynamicStoreDnsRegistrar {
    fn register(&self, _utun_name: &str, _servers: &[&str]) -> Result<Box<dyn Send>> {
        anyhow::bail!("SCDynamicStore temporary DNS requires macOS")
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::TemporaryDnsRegistrar;
    use anyhow::{Context, Result, bail};
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};

    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const CF_NUMBER_SINT32_TYPE: isize = 3;

    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: u8;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;

        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFArrayCreate(
            allocator: *const c_void,
            values: *const *const c_void,
            num_values: isize,
            call_backs: *const c_void,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_call_backs: *const c_void,
            value_call_backs: *const c_void,
        ) -> *const c_void;
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCreate(
            allocator: *const c_void,
            name: *const c_void,
            callout: *const c_void,
            context: *const c_void,
        ) -> *const c_void;
        fn SCDynamicStoreAddTemporaryValue(
            store: *const c_void,
            key: *const c_void,
            value: *const c_void,
        ) -> u8;
        fn SCError() -> i32;
        fn SCErrorString(status: i32) -> *const c_char;
    }

    struct CfRef(*const c_void);

    impl CfRef {
        fn new(ptr: *const c_void, what: &str) -> Result<Self> {
            if ptr.is_null() {
                bail!("{what} returned null");
            }
            Ok(Self(ptr))
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // Safety: `CfRef` owns a retained CoreFoundation object reference.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    struct ScDnsLease(usize);

    // Safety: `SCDynamicStoreRef` is only dropped via `CFRelease` when the lease ends.
    unsafe impl Send for ScDnsLease {}

    impl Drop for ScDnsLease {
        fn drop(&mut self) {
            if self.0 != 0 {
                // Safety: `self.0` is the sole retained `SCDynamicStoreRef` for this lease.
                unsafe { CFRelease(self.0 as *const c_void) };
            }
        }
    }

    fn cf_string(text: &str) -> Result<CfRef> {
        let ptr = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                text.as_ptr(),
                text.len() as isize,
                CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfRef::new(ptr, "CFStringCreateWithBytes")
    }

    fn cf_string_array(items: &[&str]) -> Result<CfRef> {
        let mut owned = Vec::with_capacity(items.len());
        let mut ptrs = Vec::with_capacity(items.len());
        for item in items {
            let s = cf_string(item)?;
            ptrs.push(s.as_ptr());
            owned.push(s);
        }
        let ptr = unsafe {
            CFArrayCreate(
                std::ptr::null(),
                ptrs.as_ptr(),
                ptrs.len() as isize,
                (&raw const kCFTypeArrayCallBacks).cast(),
            )
        };
        drop(owned);
        CfRef::new(ptr, "CFArrayCreate")
    }

    fn last_sc_error() -> String {
        let code = unsafe { SCError() };
        let msg = unsafe { SCErrorString(code) };
        if msg.is_null() {
            format!("SCError {code}")
        } else {
            let text = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
            format!("{text} ({code})")
        }
    }

    /// Production registrar backed by `SCDynamicStoreAddTemporaryValue`.
    #[derive(Debug, Default)]
    pub struct ScDynamicStoreDnsRegistrar;

    impl TemporaryDnsRegistrar for ScDynamicStoreDnsRegistrar {
        fn register(&self, utun_name: &str, servers: &[&str]) -> Result<Box<dyn Send>> {
            if servers.is_empty() {
                bail!("temporary DNS registration requires at least one server address");
            }
            let label = cf_string(&format!("xp-tun-helper {utun_name}"))?;
            let store_ptr = unsafe {
                SCDynamicStoreCreate(
                    std::ptr::null(),
                    label.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if store_ptr.is_null() {
                bail!("SCDynamicStoreCreate failed: {}", last_sc_error());
            }
            let lease = ScDnsLease(store_ptr as usize);

            let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
            let key = cf_string(&format!(
                "State:/Network/Service/cc.ivanli.xp.tun-{}-{seq}/DNS",
                std::process::id()
            ))?;

            let addr_array = cf_string_array(servers)?;
            let domains = cf_string_array(&[""])?;
            let order_val: i32 = 1;
            let order_num = CfRef::new(
                unsafe {
                    CFNumberCreate(
                        std::ptr::null(),
                        CF_NUMBER_SINT32_TYPE,
                        (&order_val as *const i32).cast(),
                    )
                },
                "CFNumberCreate",
            )?;
            let order_ptrs = [order_num.as_ptr()];
            let orders = CfRef::new(
                unsafe {
                    CFArrayCreate(
                        std::ptr::null(),
                        order_ptrs.as_ptr(),
                        order_ptrs.len() as isize,
                        (&raw const kCFTypeArrayCallBacks).cast(),
                    )
                },
                "CFArrayCreate orders",
            )?;

            let k_servers = cf_string("ServerAddresses")?;
            let k_domains = cf_string("SupplementalMatchDomains")?;
            let k_orders = cf_string("SupplementalMatchOrders")?;
            let keys = [k_servers.as_ptr(), k_domains.as_ptr(), k_orders.as_ptr()];
            let vals = [addr_array.as_ptr(), domains.as_ptr(), orders.as_ptr()];
            let dict = CfRef::new(
                unsafe {
                    CFDictionaryCreate(
                        std::ptr::null(),
                        keys.as_ptr(),
                        vals.as_ptr(),
                        keys.len() as isize,
                        (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                        (&raw const kCFTypeDictionaryValueCallBacks).cast(),
                    )
                },
                "CFDictionaryCreate",
            )?;

            let ok =
                unsafe { SCDynamicStoreAddTemporaryValue(store_ptr, key.as_ptr(), dict.as_ptr()) };
            if ok == 0 {
                let err = last_sc_error();
                return Err(anyhow::anyhow!("{err}"))
                    .context("SCDynamicStoreAddTemporaryValue failed");
            }
            Ok(Box::new(lease))
        }
    }
}
