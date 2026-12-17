//! Shared outbound transport primitives for `xp-proxy` and the OpenWrt client.

pub mod hysteria2_h3;
pub mod keys;
pub mod outbound;
pub mod reality_stream;
pub mod reality_tls;

pub use outbound::{
    DialOptions, DuplexStream, Flow, Hysteria2Spec, Pool, RealitySpec, Ss2022Spec, Target,
    TransportError, TransportSpec,
};
pub use xp_proxy_core::XmuxSettings;
