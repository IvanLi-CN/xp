//! Shared outbound transport primitives for `xp-proxy` and the OpenWrt client.

pub mod hysteria2_h3;
pub mod keys;
pub mod outbound;
pub mod reality_stream;
pub mod reality_tls;

pub use outbound::{
    DialFuture, DialOptions, DuplexStream, Flow, Hysteria2Spec, Pool, RealitySpec, Ss2022Spec,
    StreamDialer, Target, TransportError, TransportSpec,
};
pub use xp_proxy_core::XmuxSettings;
#[cfg(unix)]
pub use xp_proxy_core::socket_protect::socket_protector_fn;
pub use xp_proxy_core::socket_protect::{
    IfIndexSocketProtector, InterfaceSocketProtector, SocketProtector,
};
