//! Protocol and control-plane primitives for the native XP data plane.

pub mod control;
pub mod fallback;
pub mod metrics;
pub mod reality;
pub mod ss2022;
pub mod tls13;
pub mod tls_hello;
pub mod transport;
pub mod vless;
pub mod xhttp;

pub use control::{
    CONTROL_PROTOCOL_VERSION, ControlOperation, ControlRequest, ControlResponse, FallbackSnapshot,
    GenerationManager, GenerationState, ListenerSnapshot, MembershipRef, ProxySnapshot,
    RealitySnapshot, UserSnapshot, XmuxSnapshot,
};
pub use metrics::{
    MembershipTrafficCounter, MembershipTrafficRegistry, MembershipTrafficStats, TrafficCounter,
    TrafficSnapshot,
};
pub use ss2022::{
    ClientConfig, ReplayCache, ServerConfig, ServerUser, Ss2022Error, SsAddress, UdpRequest,
    UdpResponseControl, accept_tcp, connect_tcp, decode_udp_request, decode_udp_response,
    decode_udp_response_with_control, encode_udp_request, encode_udp_response,
};
pub use transport::{RealityConfig, XhttpConfig, XmuxSettings};
pub use vless::{VlessRequest, VlessRequestError, authorized_user};
