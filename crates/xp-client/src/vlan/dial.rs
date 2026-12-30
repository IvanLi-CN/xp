//! Hub stream dialer abstraction and 4-step Ed25519 challenge-response client handshake.

use crate::config::{TransportConfig, resolve_address_with_upstream};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use xp_proxy_core::vlan_auth::{
    VlanAuthContext, public_key_from_seed, random_nonce, sign_auth_transcript,
};
use xp_proxy_core::vlan_wire::{
    ClientHello, FRAME_CLIENT_AUTH, FRAME_CLIENT_HELLO, FRAME_ERROR_CLOSE, FRAME_SERVER_CHALLENGE,
    FRAME_SERVER_READY, ServerReady, VLAN_HANDSHAKE_MAX_FRAME_LEN, VLAN_MAX_PAYLOAD_MTU,
    VLAN_MIN_PAYLOAD_MTU, decode_error_close, decode_server_challenge, encode_vlan_frame,
    read_vlan_frame, write_vlan_frame,
};
use xp_transport::{
    Flow, Hysteria2Spec, RealitySpec, VlanDialError, XmuxSettings, open_hysteria2_vlan_stream,
    open_reality_vlan_stream,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// One dialable Hub endpoint resolved from the client projection and endpoint catalog.
#[derive(Debug, Clone)]
pub struct ResolvedHubEndpoint {
    pub endpoint_id: String,
    pub address: String,
    pub transport: TransportConfig,
}

/// Authority identifiers required to bind `CLIENT_AUTH` to this Hub and Virtual LAN.
#[derive(Debug, Clone)]
pub struct HandshakeContext {
    pub cluster_id: String,
    pub hub_node_id: String,
    pub endpoint_id: String,
    pub vlan_id: String,
    pub user_id: String,
}

/// Error returned by [`perform_client_handshake`].
#[derive(Debug, PartialEq, Eq)]
pub enum HandshakeError {
    Dial(VlanDialError),
    HubClose(String),
    Protocol(String),
    Io(String),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dial(err) => write!(f, "{err}"),
            Self::HubClose(reason) => {
                write!(f, "hub closed handshake with error code: {reason}")
            }
            Self::Protocol(msg) => write!(f, "handshake protocol error: {msg}"),
            Self::Io(msg) => write!(f, "handshake I/O failed: {msg}"),
        }
    }
}

impl std::error::Error for HandshakeError {}

impl From<VlanDialError> for HandshakeError {
    fn from(err: VlanDialError) -> Self {
        Self::Dial(err)
    }
}

/// Abstraction enabling deterministic mock Hubs in unit tests alongside real transports.
pub trait VlanHubDialer: Send + Sync {
    fn dial(
        &self,
        endpoint: &ResolvedHubEndpoint,
        vlan_id: &str,
        pipelined_hello: &[u8],
        protector: Option<Arc<dyn xp_transport::SocketProtector>>,
        dns_upstream: SocketAddr,
        allow_system_fallback: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Flow, VlanDialError>> + Send + '_>>;
}

/// Production dialer using standalone REALITY `0x04` and Hysteria2 `0x402` Hub streams.
#[derive(Debug, Default)]
pub struct RealHubDialer;

impl VlanHubDialer for RealHubDialer {
    fn dial(
        &self,
        endpoint: &ResolvedHubEndpoint,
        vlan_id: &str,
        pipelined_hello: &[u8],
        protector: Option<Arc<dyn xp_transport::SocketProtector>>,
        dns_upstream: SocketAddr,
        allow_system_fallback: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Flow, VlanDialError>> + Send + '_>> {
        let endpoint = endpoint.clone();
        let vlan_id = vlan_id.to_owned();
        let pipelined_hello = pipelined_hello.to_vec();
        Box::pin(async move {
            let remote = if let Ok(literal) = endpoint.address.parse::<SocketAddr>() {
                literal
            } else {
                resolve_address_with_upstream(
                    &endpoint.address,
                    dns_upstream,
                    protector.as_deref(),
                    allow_system_fallback,
                )
                .await
                .map_err(|err| {
                    let msg = format!("{err:#}");
                    if protector.is_some() && msg.to_ascii_lowercase().contains("protect") {
                        VlanDialError::Protect(msg)
                    } else {
                        VlanDialError::Connect(msg)
                    }
                })?
            };
            match &endpoint.transport {
                TransportConfig::Reality {
                    server_name,
                    server_public_key,
                    private_key,
                    short_id,
                    path,
                    uuid,
                } => {
                    let uuid = uuid
                        .parse()
                        .map_err(|err| VlanDialError::Protocol(format!("reality uuid: {err}")))?;
                    let spec = RealitySpec {
                        remote,
                        server_name: server_name.clone(),
                        server_public_key: server_public_key.clone(),
                        private_key: private_key.clone(),
                        short_id: short_id.clone(),
                        path: path.clone(),
                        uuid,
                        xmux: XmuxSettings::default(),
                    };
                    open_reality_vlan_stream(
                        &spec,
                        &vlan_id,
                        &pipelined_hello,
                        protector.as_deref(),
                    )
                    .await
                }
                TransportConfig::Hysteria2 {
                    server_name,
                    auth,
                    cert_pin_sha256,
                    obfs_password,
                    allow_insecure,
                } => {
                    let spec = Hysteria2Spec {
                        remote,
                        server_name: server_name.clone(),
                        auth: auth.clone(),
                        cert_pin_sha256: cert_pin_sha256.clone(),
                        obfs_password: obfs_password.clone(),
                        allow_insecure: *allow_insecure,
                    };
                    open_hysteria2_vlan_stream(
                        &spec,
                        &vlan_id,
                        &pipelined_hello,
                        protector.as_deref(),
                    )
                    .await
                }
                TransportConfig::Ss2022 { .. } => Err(VlanDialError::Protocol(
                    "ss2022 endpoints cannot carry Virtual LAN Hub streams".into(),
                )),
            }
        })
    }
}

/// Dials `endpoint` with a pipelined `CLIENT_HELLO` and completes the 4-step Ed25519 auth.
pub async fn perform_client_handshake(
    dialer: &dyn VlanHubDialer,
    endpoint: &ResolvedHubEndpoint,
    ctx: &HandshakeContext,
    peer_seed: &[u8; 32],
    protector: Option<Arc<dyn xp_transport::SocketProtector>>,
    dns_upstream: SocketAddr,
    allow_system_fallback: bool,
) -> Result<(Flow, ServerReady), HandshakeError> {
    let peer_public_key =
        public_key_from_seed(peer_seed).map_err(|err| HandshakeError::Protocol(err.to_string()))?;
    let client_nonce = random_nonce().map_err(|err| HandshakeError::Protocol(err.to_string()))?;
    let hello = ClientHello {
        vlan_id: ctx.vlan_id.clone(),
        peer_public_key,
        client_nonce,
    };
    let hello_payload = hello
        .encode()
        .map_err(|err| HandshakeError::Protocol(err.to_string()))?;
    let hello_frame = encode_vlan_frame(FRAME_CLIENT_HELLO, 0, 0, &hello_payload)
        .map_err(|err| HandshakeError::Protocol(err.to_string()))?;

    let mut stream = dialer
        .dial(
            endpoint,
            &ctx.vlan_id,
            &hello_frame,
            protector,
            dns_upstream,
            allow_system_fallback,
        )
        .await?;

    let challenge_frame = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_vlan_frame(&mut stream, VLAN_HANDSHAKE_MAX_FRAME_LEN),
    )
    .await
    .map_err(|_| HandshakeError::Io("SERVER_CHALLENGE timed out".into()))?
    .map_err(|err| HandshakeError::Protocol(err.to_string()))?
    .ok_or_else(|| HandshakeError::Io("stream closed before SERVER_CHALLENGE".into()))?;

    if challenge_frame.frame_type == FRAME_ERROR_CLOSE {
        let reason = decode_error_close(&challenge_frame.payload)
            .map_err(|err| HandshakeError::Protocol(err.to_string()))?;
        return Err(HandshakeError::HubClose(reason));
    }
    if challenge_frame.frame_type != FRAME_SERVER_CHALLENGE {
        return Err(HandshakeError::Protocol(format!(
            "expected SERVER_CHALLENGE, got 0x{:02x}",
            challenge_frame.frame_type
        )));
    }
    let server_nonce = decode_server_challenge(&challenge_frame.payload)
        .map_err(|err| HandshakeError::Protocol(err.to_string()))?;

    let auth_ctx = VlanAuthContext {
        cluster_id: &ctx.cluster_id,
        hub_node_id: &ctx.hub_node_id,
        endpoint_id: &ctx.endpoint_id,
        vlan_id: &ctx.vlan_id,
        user_id: &ctx.user_id,
        peer_public_key: &peer_public_key,
        client_nonce: &client_nonce,
        server_nonce: &server_nonce,
    };
    let signature = sign_auth_transcript(peer_seed, &auth_ctx)
        .map_err(|err| HandshakeError::Protocol(err.to_string()))?;
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        write_vlan_frame(&mut stream, FRAME_CLIENT_AUTH, 0, 0, &signature),
    )
    .await
    .map_err(|_| HandshakeError::Io("CLIENT_AUTH write timed out".into()))?
    .map_err(|err| HandshakeError::Io(err.to_string()))?;

    let ready_frame = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_vlan_frame(&mut stream, VLAN_HANDSHAKE_MAX_FRAME_LEN),
    )
    .await
    .map_err(|_| HandshakeError::Io("SERVER_READY timed out".into()))?
    .map_err(|err| HandshakeError::Protocol(err.to_string()))?
    .ok_or_else(|| HandshakeError::Io("stream closed before SERVER_READY".into()))?;

    if ready_frame.frame_type == FRAME_ERROR_CLOSE {
        let reason = decode_error_close(&ready_frame.payload)
            .map_err(|err| HandshakeError::Protocol(err.to_string()))?;
        return Err(HandshakeError::HubClose(reason));
    }
    if ready_frame.frame_type != FRAME_SERVER_READY {
        return Err(HandshakeError::Protocol(format!(
            "expected SERVER_READY, got 0x{:02x}",
            ready_frame.frame_type
        )));
    }
    let ready = ServerReady::decode(&ready_frame.payload)
        .map_err(|err| HandshakeError::Protocol(err.to_string()))?;
    if !(VLAN_MIN_PAYLOAD_MTU..=VLAN_MAX_PAYLOAD_MTU).contains(&ready.payload_mtu) {
        return Err(HandshakeError::Protocol(format!(
            "negotiated payload_mtu {} out of range",
            ready.payload_mtu
        )));
    }
    Ok((stream, ready))
}
