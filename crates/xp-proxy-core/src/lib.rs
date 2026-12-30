//! Protocol and control-plane primitives for the native XP data plane.

pub mod control;
pub mod control_vlan;
pub mod fallback;
pub mod hysteria2;
pub mod metrics;
pub mod reality;
#[cfg(unix)]
pub mod scm_rights;
pub mod socket_protect;
pub mod ss2022;
pub mod tls13;
pub mod tls_hello;
pub mod transport;
pub mod vlan_auth;
pub mod vlan_wire;
pub mod vless;
pub mod xhttp;

pub use control::{
    CONTROL_PROTOCOL_VERSION, ControlOperation, ControlRequest, ControlResponse, FallbackSnapshot,
    GenerationManager, GenerationState, Hysteria2BandwidthSnapshot, Hysteria2CongestionSnapshot,
    Hysteria2HopRangeSnapshot, Hysteria2MasqueradeSnapshot, Hysteria2QuicSnapshot,
    ListenerSnapshot, MembershipRef, ProxySnapshot, RealitySnapshot, UserSnapshot,
    VirtualLanPeerSnapshot, VirtualLanSnapshot, XmuxSnapshot,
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
