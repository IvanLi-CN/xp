use base64::Engine as _;

use crate::{
    domain::{Endpoint, EndpointKind},
    protocol::{
        SS2022_METHOD_2022_BLAKE3_AES_128_GCM, SS2022_PSK_LEN_BYTES_AES_128, Ss2022EndpointMeta,
        VLESS_XHTTP_PATH, VlessRealityTransport, VlessRealityVisionTcpEndpointMeta,
        validate_short_id,
    },
    xray::proto::xray,
};

const TYPE_ADD_USER_OPERATION: &str = "xray.app.proxyman.command.AddUserOperation";
const TYPE_REMOVE_USER_OPERATION: &str = "xray.app.proxyman.command.RemoveUserOperation";
const TYPE_PROXYMAN_RECEIVER_CONFIG: &str = "xray.app.proxyman.ReceiverConfig";
const TYPE_VLESS_INBOUND_CONFIG: &str = "xray.proxy.vless.inbound.Config";
const TYPE_VLESS_ACCOUNT: &str = "xray.proxy.vless.Account";
const TYPE_SS2022_MULTIUSER_SERVER_CONFIG: &str =
    "xray.proxy.shadowsocks_2022.MultiUserServerConfig";
const TYPE_SS2022_ACCOUNT: &str = "xray.proxy.shadowsocks_2022.Account";
const TYPE_TCP_TRANSPORT_CONFIG: &str = "xray.transport.internet.tcp.Config";
const TYPE_SPLITHTTP_TRANSPORT_CONFIG: &str = "xray.transport.internet.splithttp.Config";
const TYPE_REALITY_SECURITY_CONFIG: &str = "xray.transport.internet.reality.Config";
const TYPE_SOCKS_SERVER_CONFIG: &str = "xray.proxy.socks.ServerConfig";
const TYPE_VLESS_OUTBOUND_CONFIG: &str = "xray.proxy.vless.outbound.Config";
const TYPE_FREEDOM_CONFIG: &str = "xray.proxy.freedom.Config";
const TYPE_ROUTING_CONFIG: &str = "xray.app.router.Config";

// In Xray-core, TypedMessage.Type is set to `message.ProtoReflect().Descriptor().FullName()`.
// Therefore the correct type string is the protobuf full name, e.g. "xray.app.proxyman.command.AddUserOperation".
pub fn to_typed_message<T: prost::Message>(
    type_name: &'static str,
    msg: &T,
) -> xray::common::serial::TypedMessage {
    xray::common::serial::TypedMessage {
        r#type: type_name.to_string(),
        value: msg.encode_to_vec(),
    }
}

#[derive(Debug)]
pub enum BuildError {
    InvalidEndpointMeta {
        endpoint_id: String,
        kind: EndpointKind,
        reason: String,
    },
    InvalidUserCredentials {
        email: String,
        kind: EndpointKind,
        reason: String,
    },
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEndpointMeta {
                endpoint_id,
                kind,
                reason,
            } => write!(
                f,
                "invalid endpoint.meta for {kind:?} ({endpoint_id}): {reason}"
            ),
            Self::InvalidUserCredentials {
                email,
                kind,
                reason,
            } => write!(
                f,
                "invalid user credentials for {kind:?} ({email}): {reason}"
            ),
        }
    }
}

impl std::error::Error for BuildError {}

fn parse_vless_meta(endpoint: &Endpoint) -> Result<VlessRealityVisionTcpEndpointMeta, BuildError> {
    serde_json::from_value(endpoint.meta.clone()).map_err(|e| BuildError::InvalidEndpointMeta {
        endpoint_id: endpoint.endpoint_id.clone(),
        kind: endpoint.kind.clone(),
        reason: e.to_string(),
    })
}

fn normalize_reality_dest_for_xray(dest: &str) -> String {
    let trimmed = dest.trim();
    let trimmed = trimmed.strip_prefix("tcp://").unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix("tcp:").unwrap_or(trimmed);
    trimmed.to_string()
}

fn normalize_reality_fingerprint(fingerprint: &str) -> String {
    let trimmed = fingerprint.trim();
    if trimmed.is_empty() {
        "chrome".to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_ss2022_meta(endpoint: &Endpoint) -> Result<Ss2022EndpointMeta, BuildError> {
    serde_json::from_value(endpoint.meta.clone()).map_err(|e| BuildError::InvalidEndpointMeta {
        endpoint_id: endpoint.endpoint_id.clone(),
        kind: endpoint.kind.clone(),
        reason: e.to_string(),
    })
}

fn listen_ip_any() -> xray::common::net::IpOrDomain {
    xray::common::net::IpOrDomain {
        address: Some(xray::common::net::ip_or_domain::Address::Ip(vec![
            0, 0, 0, 0,
        ])),
    }
}

fn port_list_single(port: u16) -> xray::common::net::PortList {
    xray::common::net::PortList {
        range: vec![xray::common::net::PortRange {
            from: port as u32,
            to: port as u32,
        }],
    }
}

fn tcp_transport_settings() -> xray::transport::internet::TransportConfig {
    let tcp = xray::transport::internet::tcp::Config {
        header_settings: None,
        accept_proxy_protocol: false,
    };
    xray::transport::internet::TransportConfig {
        protocol_name: "tcp".to_string(),
        settings: Some(to_typed_message(TYPE_TCP_TRANSPORT_CONFIG, &tcp)),
    }
}

fn xhttp_transport_settings() -> xray::transport::internet::TransportConfig {
    let xhttp = xray::transport::internet::splithttp::Config {
        path: VLESS_XHTTP_PATH.to_string(),
        mode: "stream-one".to_string(),
        ..Default::default()
    };
    xray::transport::internet::TransportConfig {
        protocol_name: "splithttp".to_string(),
        settings: Some(to_typed_message(TYPE_SPLITHTTP_TRANSPORT_CONFIG, &xhttp)),
    }
}
fn business_inbound_socket_settings() -> xray::transport::internet::SocketConfig {
    xray::transport::internet::SocketConfig {
        tcp_keep_alive_interval: 30,
        tcp_keep_alive_idle: 300,
        tcp_user_timeout: 10_000,
        ..Default::default()
    }
}

fn decode_reality_private_key_b64url_nopad(
    endpoint: &Endpoint,
    private_key_b64url_nopad: &str,
) -> Result<Vec<u8>, BuildError> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(private_key_b64url_nopad)
        .map_err(|e| BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint_id.clone(),
            kind: endpoint.kind.clone(),
            reason: format!("reality_keys.private_key base64url decode error: {e}"),
        })?;
    if bytes.len() != crate::protocol::REALITY_X25519_PRIVATE_KEY_LEN_BYTES {
        return Err(BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint_id.clone(),
            kind: endpoint.kind.clone(),
            reason: format!(
                "reality_keys.private_key invalid length: expected {}, got {}",
                crate::protocol::REALITY_X25519_PRIVATE_KEY_LEN_BYTES,
                bytes.len()
            ),
        });
    }
    Ok(bytes)
}

fn decode_short_id_hex(endpoint: &Endpoint, short_id_hex: &str) -> Result<Vec<u8>, BuildError> {
    validate_short_id(short_id_hex).map_err(|e| BuildError::InvalidEndpointMeta {
        endpoint_id: endpoint.endpoint_id.clone(),
        kind: endpoint.kind.clone(),
        reason: format!("invalid short_id: {e}"),
    })?;
    hex::decode(short_id_hex).map_err(|e| BuildError::InvalidEndpointMeta {
        endpoint_id: endpoint.endpoint_id.clone(),
        kind: endpoint.kind.clone(),
        reason: format!("short_id hex decode error: {e}"),
    })
}

fn validate_ss2022_psk_b64(
    endpoint: &Endpoint,
    psk_b64: &str,
    field: &'static str,
) -> Result<(), BuildError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(psk_b64)
        .map_err(|e| BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint_id.clone(),
            kind: endpoint.kind.clone(),
            reason: format!("{field} base64 decode error: {e}"),
        })?;
    if decoded.len() != SS2022_PSK_LEN_BYTES_AES_128 {
        return Err(BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint_id.clone(),
            kind: endpoint.kind.clone(),
            reason: format!(
                "{field} invalid length: expected {SS2022_PSK_LEN_BYTES_AES_128}, got {}",
                decoded.len()
            ),
        });
    }
    Ok(())
}

pub fn build_remove_user_operation(email: &str) -> xray::common::serial::TypedMessage {
    let op = xray::app::proxyman::command::RemoveUserOperation {
        email: email.to_string(),
    };
    to_typed_message(TYPE_REMOVE_USER_OPERATION, &op)
}

pub fn build_add_user_operation(
    endpoint: &Endpoint,
    email: &str,
    vless_uuid: Option<&str>,
    ss2022_user_psk_b64: Option<&str>,
) -> Result<xray::common::serial::TypedMessage, BuildError> {
    match endpoint.kind {
        EndpointKind::VlessRealityVisionTcp => {
            let uuid = vless_uuid.ok_or_else(|| BuildError::InvalidUserCredentials {
                email: email.to_string(),
                kind: endpoint.kind.clone(),
                reason: "missing vless_uuid".to_string(),
            })?;
            let meta = parse_vless_meta(endpoint)?;

            let account = xray::proxy::vless::Account {
                id: uuid.to_string(),
                flow: match meta.transport {
                    VlessRealityTransport::VisionTcp => "xtls-rprx-vision".to_string(),
                    VlessRealityTransport::Xhttp => String::new(),
                },
                encryption: "none".to_string(),
                xor_mode: 0,
                seconds: 0,
                padding: String::new(),
                reverse: None,
                testpre: 0,
                testseed: vec![],
            };

            let user = xray::common::protocol::User {
                level: 0,
                email: email.to_string(),
                account: Some(to_typed_message(TYPE_VLESS_ACCOUNT, &account)),
            };

            let op = xray::app::proxyman::command::AddUserOperation { user: Some(user) };
            Ok(to_typed_message(TYPE_ADD_USER_OPERATION, &op))
        }
        EndpointKind::Hysteria2 => Err(BuildError::InvalidUserCredentials {
            email: email.to_string(),
            kind: endpoint.kind.clone(),
            reason: "hysteria2 is served by the native data plane only".to_string(),
        }),
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
            let user_psk_b64 =
                ss2022_user_psk_b64.ok_or_else(|| BuildError::InvalidUserCredentials {
                    email: email.to_string(),
                    kind: endpoint.kind.clone(),
                    reason: "missing ss2022_user_psk_b64".to_string(),
                })?;

            let meta = parse_ss2022_meta(endpoint)?;
            if meta.method != SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
                return Err(BuildError::InvalidEndpointMeta {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    kind: endpoint.kind.clone(),
                    reason: format!(
                        "ss2022 method must be {SS2022_METHOD_2022_BLAKE3_AES_128_GCM}, got {}",
                        meta.method
                    ),
                });
            }
            validate_ss2022_psk_b64(
                endpoint,
                &meta.server_psk_b64,
                "endpoint.meta.server_psk_b64",
            )?;
            validate_ss2022_psk_b64(endpoint, user_psk_b64, "user_psk_b64")?;

            let account = xray::proxy::shadowsocks_2022::Account {
                key: user_psk_b64.to_string(),
            };
            let user = xray::common::protocol::User {
                level: 0,
                email: email.to_string(),
                account: Some(to_typed_message(TYPE_SS2022_ACCOUNT, &account)),
            };

            let op = xray::app::proxyman::command::AddUserOperation { user: Some(user) };
            Ok(to_typed_message(TYPE_ADD_USER_OPERATION, &op))
        }
    }
}

pub fn build_reverse_add_user_operation(
    endpoint: &Endpoint,
    email: &str,
    vless_uuid: &str,
    reverse_tag: &str,
) -> Result<xray::common::serial::TypedMessage, BuildError> {
    if endpoint.kind != EndpointKind::VlessRealityVisionTcp {
        return Err(BuildError::InvalidUserCredentials {
            email: email.to_string(),
            kind: endpoint.kind.clone(),
            reason: "reverse relay requires a VLESS endpoint".to_string(),
        });
    }
    let meta = parse_vless_meta(endpoint)?;
    let account = xray::proxy::vless::Account {
        id: vless_uuid.to_string(),
        flow: match meta.transport {
            VlessRealityTransport::VisionTcp => "xtls-rprx-vision".to_string(),
            VlessRealityTransport::Xhttp => String::new(),
        },
        encryption: "none".to_string(),
        xor_mode: 0,
        seconds: 0,
        padding: String::new(),
        reverse: Some(xray::proxy::vless::Reverse {
            tag: reverse_tag.to_string(),
        }),
        testpre: 0,
        testseed: Vec::new(),
    };
    let user = xray::common::protocol::User {
        level: 0,
        email: email.to_string(),
        account: Some(to_typed_message(TYPE_VLESS_ACCOUNT, &account)),
    };
    Ok(to_typed_message(
        TYPE_ADD_USER_OPERATION,
        &xray::app::proxyman::command::AddUserOperation { user: Some(user) },
    ))
}

pub fn build_add_inbound_request(
    endpoint: &Endpoint,
) -> Result<xray::app::proxyman::command::AddInboundRequest, BuildError> {
    match endpoint.kind {
        EndpointKind::Hysteria2 => Err(BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint_id.clone(),
            kind: endpoint.kind.clone(),
            reason: "hysteria2 is served by the native data plane only".to_string(),
        }),
        EndpointKind::VlessRealityVisionTcp => {
            let meta = parse_vless_meta(endpoint)?;
            if !meta.short_ids.iter().any(|s| s == &meta.active_short_id) {
                return Err(BuildError::InvalidEndpointMeta {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    kind: endpoint.kind.clone(),
                    reason: "active_short_id must be included in short_ids".to_string(),
                });
            }

            let private_key =
                decode_reality_private_key_b64url_nopad(endpoint, &meta.reality_keys.private_key)?;
            let short_ids = meta
                .short_ids
                .iter()
                .map(|s| decode_short_id_hex(endpoint, s))
                .collect::<Result<Vec<_>, _>>()?;

            let dest = normalize_reality_dest_for_xray(&meta.reality.dest);
            let fingerprint = normalize_reality_fingerprint(&meta.reality.fingerprint);
            let transport = meta.transport;

            let reality = xray::transport::internet::reality::Config {
                show: false,
                dest,
                r#type: "tcp".to_string(),
                xver: 0,
                server_names: meta.reality.server_names,
                private_key,
                min_client_ver: vec![],
                max_client_ver: vec![],
                max_time_diff: 0,
                short_ids,
                mldsa65_seed: vec![],
                limit_fallback_upload: None,
                limit_fallback_download: None,
                fingerprint,
                server_name: String::new(),
                public_key: vec![],
                short_id: vec![],
                mldsa65_verify: vec![],
                spider_x: String::new(),
                spider_y: vec![],
                master_key_log: String::new(),
            };

            let (protocol_name, transport_settings) = match transport {
                VlessRealityTransport::VisionTcp => {
                    ("tcp".to_string(), vec![tcp_transport_settings()])
                }
                VlessRealityTransport::Xhttp => {
                    ("splithttp".to_string(), vec![xhttp_transport_settings()])
                }
            };

            let stream_settings = xray::transport::internet::StreamConfig {
                address: None,
                port: 0,
                protocol_name,
                transport_settings,
                security_type: TYPE_REALITY_SECURITY_CONFIG.to_string(),
                security_settings: vec![to_typed_message(TYPE_REALITY_SECURITY_CONFIG, &reality)],
                socket_settings: Some(business_inbound_socket_settings()),
            };

            let receiver_settings = xray::app::proxyman::ReceiverConfig {
                port_list: Some(port_list_single(endpoint.port)),
                listen: Some(listen_ip_any()),
                stream_settings: Some(stream_settings),
                receive_original_destination: false,
                sniffing_settings: None,
            };

            let proxy_settings = xray::proxy::vless::inbound::Config {
                clients: vec![],
                fallbacks: vec![],
                decryption: "none".to_string(),
                xor_mode: 0,
                seconds_from: 0,
                seconds_to: 0,
                padding: String::new(),
            };

            let inbound = xray::core::InboundHandlerConfig {
                tag: endpoint.tag.clone(),
                receiver_settings: Some(to_typed_message(
                    TYPE_PROXYMAN_RECEIVER_CONFIG,
                    &receiver_settings,
                )),
                proxy_settings: Some(to_typed_message(TYPE_VLESS_INBOUND_CONFIG, &proxy_settings)),
            };

            Ok(xray::app::proxyman::command::AddInboundRequest {
                inbound: Some(inbound),
            })
        }
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
            let meta = parse_ss2022_meta(endpoint)?;
            if meta.method != SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
                return Err(BuildError::InvalidEndpointMeta {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    kind: endpoint.kind.clone(),
                    reason: format!(
                        "ss2022 method must be {SS2022_METHOD_2022_BLAKE3_AES_128_GCM}, got {}",
                        meta.method
                    ),
                });
            }
            validate_ss2022_psk_b64(
                endpoint,
                &meta.server_psk_b64,
                "endpoint.meta.server_psk_b64",
            )?;

            let stream_settings = xray::transport::internet::StreamConfig {
                address: None,
                port: 0,
                protocol_name: "tcp".to_string(),
                transport_settings: vec![tcp_transport_settings()],
                security_type: String::new(),
                security_settings: vec![],
                socket_settings: Some(business_inbound_socket_settings()),
            };

            let receiver_settings = xray::app::proxyman::ReceiverConfig {
                port_list: Some(port_list_single(endpoint.port)),
                listen: Some(listen_ip_any()),
                stream_settings: Some(stream_settings),
                receive_original_destination: false,
                sniffing_settings: None,
            };

            let proxy_settings = xray::proxy::shadowsocks_2022::MultiUserServerConfig {
                method: SS2022_METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
                key: meta.server_psk_b64,
                users: vec![],
                network: vec![
                    xray::common::net::Network::Tcp as i32,
                    xray::common::net::Network::Udp as i32,
                ],
            };

            let inbound = xray::core::InboundHandlerConfig {
                tag: endpoint.tag.clone(),
                receiver_settings: Some(to_typed_message(
                    TYPE_PROXYMAN_RECEIVER_CONFIG,
                    &receiver_settings,
                )),
                proxy_settings: Some(to_typed_message(
                    TYPE_SS2022_MULTIUSER_SERVER_CONFIG,
                    &proxy_settings,
                )),
            };

            Ok(xray::app::proxyman::command::AddInboundRequest {
                inbound: Some(inbound),
            })
        }
    }
}

/// Build the loopback-only SOCKS portal used by a Rendezvous. It deliberately disables UDP and
/// authenticates every connection so an unmatched or unauthenticated socket cannot become a
/// general-purpose proxy.
pub fn build_reverse_socks_inbound_request(
    tag: &str,
    username: &str,
    password: &str,
) -> xray::app::proxyman::command::AddInboundRequest {
    build_reverse_socks_inbound_request_on_address(tag, username, password, [127, 0, 0, 1])
}

/// Test-only/spike variant that permits a container bridge address. Production callers must use
/// `build_reverse_socks_inbound_request`, which is fixed to loopback.
pub fn build_reverse_socks_inbound_request_on_address(
    tag: &str,
    username: &str,
    password: &str,
    listen_address: [u8; 4],
) -> xray::app::proxyman::command::AddInboundRequest {
    let receiver_settings = xray::app::proxyman::ReceiverConfig {
        port_list: Some(xray::common::net::PortList {
            range: vec![xray::common::net::PortRange {
                from: 10086,
                to: 10086,
            }],
        }),
        listen: Some(xray::common::net::IpOrDomain {
            address: Some(xray::common::net::ip_or_domain::Address::Ip(
                listen_address.to_vec(),
            )),
        }),
        stream_settings: Some(xray::transport::internet::StreamConfig {
            address: None,
            port: 0,
            protocol_name: "tcp".to_string(),
            transport_settings: vec![tcp_transport_settings()],
            security_type: String::new(),
            security_settings: Vec::new(),
            socket_settings: None,
        }),
        // The SOCKS request supplies the destination. Preserving the listener's original
        // destination would make Xray treat the portal itself as a loopback target.
        receive_original_destination: false,
        sniffing_settings: None,
    };
    let proxy_settings = xray::proxy::socks::ServerConfig {
        auth_type: xray::proxy::socks::AuthType::Password as i32,
        accounts: std::collections::HashMap::from([(username.to_string(), password.to_string())]),
        address: None,
        udp_enabled: false,
        user_level: 0,
    };
    xray::app::proxyman::command::AddInboundRequest {
        inbound: Some(xray::core::InboundHandlerConfig {
            tag: tag.to_string(),
            receiver_settings: Some(to_typed_message(
                TYPE_PROXYMAN_RECEIVER_CONFIG,
                &receiver_settings,
            )),
            proxy_settings: Some(to_typed_message(TYPE_SOCKS_SERVER_CONFIG, &proxy_settings)),
        }),
    }
}
#[derive(Debug, Clone)]
pub struct ReverseVlessEndpoint {
    pub access_host: String,
    pub endpoint: Endpoint,
    pub target_port: u16,
    pub target_public_key_b64url_nopad: String,
    pub target_short_id_hex: String,
    pub server_name: String,
}

/// Build a target-side VLESS outbound carrying Xray's native Reverse account. The target only
/// needs the Rendezvous endpoint metadata; it does not need a managed endpoint of its own.
pub fn build_reverse_vless_outbound_request(
    tag: &str,
    reverse_tag: &str,
    uuid: &str,
    endpoint: &ReverseVlessEndpoint,
) -> Result<xray::app::proxyman::command::AddOutboundRequest, BuildError> {
    let meta = parse_vless_meta(&endpoint.endpoint)?;
    let public_key = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(endpoint.target_public_key_b64url_nopad.as_bytes())
        .map_err(|e| BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint.endpoint_id.clone(),
            kind: endpoint.endpoint.kind.clone(),
            reason: format!("reverse reality public key decode error: {e}"),
        })?;
    let short_id = hex::decode(&endpoint.target_short_id_hex).map_err(|e| {
        BuildError::InvalidEndpointMeta {
            endpoint_id: endpoint.endpoint.endpoint_id.clone(),
            kind: endpoint.endpoint.kind.clone(),
            reason: format!("reverse reality short id decode error: {e}"),
        }
    })?;
    let reality = xray::transport::internet::reality::Config {
        show: false,
        dest: String::new(),
        r#type: "tcp".to_string(),
        xver: 0,
        server_names: Vec::new(),
        private_key: Vec::new(),
        min_client_ver: Vec::new(),
        max_client_ver: Vec::new(),
        max_time_diff: 0,
        short_ids: Vec::new(),
        mldsa65_seed: Vec::new(),
        limit_fallback_upload: None,
        limit_fallback_download: None,
        fingerprint: normalize_reality_fingerprint(&meta.reality.fingerprint),
        server_name: endpoint.server_name.clone(),
        public_key,
        short_id,
        mldsa65_verify: Vec::new(),
        spider_x: String::new(),
        spider_y: Vec::new(),
        master_key_log: String::new(),
    };
    let (protocol_name, transport_settings) = match meta.transport {
        VlessRealityTransport::VisionTcp => ("tcp".to_string(), vec![tcp_transport_settings()]),
        VlessRealityTransport::Xhttp => (
            "splithttp".to_string(),
            vec![crate::xray::reverse_builder::reverse_xhttp_transport_settings()],
        ),
    };
    let stream_settings = xray::transport::internet::StreamConfig {
        address: None,
        port: 0,
        protocol_name,
        transport_settings,
        security_type: TYPE_REALITY_SECURITY_CONFIG.to_string(),
        security_settings: vec![to_typed_message(TYPE_REALITY_SECURITY_CONFIG, &reality)],
        socket_settings: Some(xray::transport::internet::SocketConfig {
            domain_strategy: xray::transport::internet::DomainStrategy::AsIs as i32,
            ..Default::default()
        }),
    };
    let account = xray::proxy::vless::Account {
        id: uuid.to_string(),
        flow: match meta.transport {
            VlessRealityTransport::VisionTcp => "xtls-rprx-vision".to_string(),
            VlessRealityTransport::Xhttp => String::new(),
        },
        encryption: "none".to_string(),
        xor_mode: 0,
        seconds: 0,
        padding: String::new(),
        reverse: Some(xray::proxy::vless::Reverse {
            tag: reverse_tag.to_string(),
        }),
        testpre: 0,
        testseed: Vec::new(),
    };
    let user = xray::common::protocol::User {
        level: 0,
        email: format!("reverse:{tag}"),
        account: Some(to_typed_message(TYPE_VLESS_ACCOUNT, &account)),
    };
    let vnext = xray::common::protocol::ServerEndpoint {
        address: Some(xray::common::net::IpOrDomain {
            address: Some(xray::common::net::ip_or_domain::Address::Domain(
                endpoint.access_host.clone(),
            )),
        }),
        port: endpoint.target_port as u32,
        user: Some(user),
    };
    let proxy_settings = xray::proxy::vless::outbound::Config { vnext: Some(vnext) };
    let sender_settings = xray::app::proxyman::SenderConfig {
        via: None,
        stream_settings: Some(stream_settings),
        proxy_settings: None,
        multiplex_settings: None,
        via_cidr: String::new(),
        target_strategy: xray::transport::internet::DomainStrategy::AsIs as i32,
    };
    Ok(xray::app::proxyman::command::AddOutboundRequest {
        outbound: Some(xray::core::OutboundHandlerConfig {
            tag: tag.to_string(),
            sender_settings: Some(to_typed_message(
                TYPE_PROXYMAN_SENDER_CONFIG,
                &sender_settings,
            )),
            proxy_settings: Some(to_typed_message(
                TYPE_VLESS_OUTBOUND_CONFIG,
                &proxy_settings,
            )),
            expire: 0,
            comment: "xp reverse mesh".to_string(),
        }),
    })
}

const TYPE_PROXYMAN_SENDER_CONFIG: &str = "xray.app.proxyman.SenderConfig";

pub fn build_reverse_freedom_outbound_request(
    tag: &str,
    loopback_host: &str,
    loopback_port: u16,
) -> xray::app::proxyman::command::AddOutboundRequest {
    let destination = xray::common::protocol::ServerEndpoint {
        address: Some(xray::common::net::IpOrDomain {
            address: Some(xray::common::net::ip_or_domain::Address::Domain(
                loopback_host.to_string(),
            )),
        }),
        port: loopback_port as u32,
        user: None,
    };
    let config = xray::proxy::freedom::Config {
        domain_strategy: xray::transport::internet::DomainStrategy::AsIs as i32,
        destination_override: Some(xray::proxy::freedom::DestinationOverride {
            server: Some(destination),
        }),
        user_level: 0,
    };
    let sender_settings = xray::app::proxyman::SenderConfig {
        via: None,
        stream_settings: None,
        proxy_settings: None,
        multiplex_settings: None,
        via_cidr: String::new(),
        target_strategy: xray::transport::internet::DomainStrategy::AsIs as i32,
    };
    xray::app::proxyman::command::AddOutboundRequest {
        outbound: Some(xray::core::OutboundHandlerConfig {
            tag: tag.to_string(),
            sender_settings: Some(to_typed_message(
                TYPE_PROXYMAN_SENDER_CONFIG,
                &sender_settings,
            )),
            proxy_settings: Some(to_typed_message(TYPE_FREEDOM_CONFIG, &config)),
            expire: 0,
            comment: "xp reverse loopback".to_string(),
        }),
    }
}

pub fn build_reverse_route_rule(
    rule_tag: &str,
    portal_tag: &str,
    origin: &str,
    outbound_tag: &str,
) -> xray::app::router::command::AddRuleRequest {
    let (domain, port) = origin
        .strip_suffix(":443")
        .map(|domain| (domain, 443))
        .unwrap_or((origin, 0));
    let rule = xray::app::router::RoutingRule {
        target_tag: Some(xray::app::router::routing_rule::TargetTag::Tag(
            outbound_tag.to_string(),
        )),
        rule_tag: rule_tag.to_string(),
        domain: vec![xray::app::router::Domain {
            r#type: xray::app::router::domain::Type::Full as i32,
            value: domain.to_string(),
        }],
        ip: Vec::new(),
        port_list: (port != 0).then(|| xray::common::net::PortList {
            range: vec![xray::common::net::PortRange {
                from: port,
                to: port,
            }],
        }),
        networks: vec![xray::common::net::Network::Tcp as i32],
        inbound_tag: vec![portal_tag.to_string()],
        protocol: Vec::new(),
    };
    let config = xray::app::router::Config {
        domain_strategy: xray::app::router::config::DomainStrategy::AsIs as i32,
        rule: vec![rule],
        balancing_rule: Vec::new(),
    };
    xray::app::router::command::AddRuleRequest {
        config: Some(to_typed_message(TYPE_ROUTING_CONFIG, &config)),
        should_append: true,
    }
}

pub fn build_reverse_block_rule(
    rule_tag: &str,
    portal_tag: &str,
    block_tag: &str,
) -> xray::app::router::command::AddRuleRequest {
    let rule = xray::app::router::RoutingRule {
        target_tag: Some(xray::app::router::routing_rule::TargetTag::Tag(
            block_tag.to_string(),
        )),
        rule_tag: rule_tag.to_string(),
        domain: Vec::new(),
        ip: Vec::new(),
        port_list: None,
        networks: vec![xray::common::net::Network::Tcp as i32],
        inbound_tag: vec![portal_tag.to_string()],
        protocol: Vec::new(),
    };
    let config = xray::app::router::Config {
        domain_strategy: xray::app::router::config::DomainStrategy::AsIs as i32,
        rule: vec![rule],
        balancing_rule: Vec::new(),
    };
    xray::app::router::command::AddRuleRequest {
        config: Some(to_typed_message(TYPE_ROUTING_CONFIG, &config)),
        should_append: true,
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn decode_typed<T: prost::Message + Default>(tm: &xray::common::serial::TypedMessage) -> T {
        T::decode(tm.value.as_slice()).unwrap()
    }
    #[test]
    fn typed_message_roundtrip_works() {
        let msg = xray::app::proxyman::command::RemoveUserOperation {
            email: "a@b".to_string(),
        };
        let tm = to_typed_message(TYPE_REMOVE_USER_OPERATION, &msg);
        assert_eq!(tm.r#type, TYPE_REMOVE_USER_OPERATION);
        let decoded: xray::app::proxyman::command::RemoveUserOperation = decode_typed(&tm);
        assert_eq!(decoded.email, "a@b");
    }

    #[test]
    fn build_remove_user_operation_sets_type_and_email() {
        let tm = build_remove_user_operation("m:u1::e1");
        assert_eq!(tm.r#type, TYPE_REMOVE_USER_OPERATION);
        let decoded: xray::app::proxyman::command::RemoveUserOperation = decode_typed(&tm);
        assert_eq!(decoded.email, "m:u1::e1");
    }

    #[test]
    fn reverse_route_requests_wrap_rules_in_router_config() {
        let request =
            build_reverse_route_rule("rule", "portal", "rvs-test.mesh.invalid:443", "freedom");
        let typed = request.config.expect("routing config");
        assert_eq!(typed.r#type, TYPE_ROUTING_CONFIG);
        let config: xray::app::router::Config = decode_typed(&typed);
        assert_eq!(config.rule.len(), 1);
        assert_eq!(config.rule[0].rule_tag, "rule");
        assert_eq!(config.rule[0].domain[0].value, "rvs-test.mesh.invalid");
        assert_eq!(
            config.rule[0].port_list.as_ref().unwrap().range[0].from,
            443
        );
        assert_eq!(config.rule[0].inbound_tag, vec!["portal".to_string()]);
    }

    #[test]
    fn build_add_user_operation_vless_encodes_uuid_and_flow() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e1().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_vless_e1().to_owned(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id()
            }),
        };

        let email = "m:u1::e1";
        let uuid = "66ad4540-b58c-4ad2-9926-ea63445a9b57";

        let tm = build_add_user_operation(&endpoint, email, Some(uuid), None).unwrap();
        assert_eq!(tm.r#type, TYPE_ADD_USER_OPERATION);

        let op: xray::app::proxyman::command::AddUserOperation = decode_typed(&tm);
        let user = op.user.unwrap();
        assert_eq!(user.email, email);

        let account_tm = user.account.unwrap();
        assert_eq!(account_tm.r#type, TYPE_VLESS_ACCOUNT);
        let account: xray::proxy::vless::Account = decode_typed(&account_tm);
        assert_eq!(account.id, uuid);
        assert_eq!(account.flow, "xtls-rprx-vision");
    }

    #[test]
    fn build_add_user_operation_vless_xhttp_clears_vision_flow() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e1().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_vless_e1().to_owned(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
                "transport": "xhttp"
            }),
        };

        let tm = build_add_user_operation(
            &endpoint,
            "m:u1::e1",
            Some("66ad4540-b58c-4ad2-9926-ea63445a9b57"),
            None,
        )
        .unwrap();
        let op: xray::app::proxyman::command::AddUserOperation = decode_typed(&tm);
        let account: xray::proxy::vless::Account = decode_typed(&op.user.unwrap().account.unwrap());
        assert_eq!(account.flow, "");
    }

    #[test]
    fn build_add_user_operation_ss2022_extracts_user_psk_from_password() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e2().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_ss_e2().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: serde_json::json!({
                "method": "2022-blake3-aes-128-gcm",
                "server_psk_b64": xp_test_fixtures::endpoint_server_psk_b64()
            }),
        };

        let email = "m:u1::e2";
        let user_psk_b64 = xp_test_fixtures::endpoint_user_psk_b64();

        let tm = build_add_user_operation(&endpoint, email, None, Some(user_psk_b64)).unwrap();
        assert_eq!(tm.r#type, TYPE_ADD_USER_OPERATION);

        let op: xray::app::proxyman::command::AddUserOperation = decode_typed(&tm);
        let user = op.user.unwrap();
        assert_eq!(user.email, email);

        let account_tm = user.account.unwrap();
        assert_eq!(account_tm.r#type, TYPE_SS2022_ACCOUNT);
        let account: xray::proxy::shadowsocks_2022::Account = decode_typed(&account_tm);
        assert_eq!(account.key, user_psk_b64);
    }

    #[test]
    fn build_add_inbound_request_vless_reality_sets_port_tag_and_reality_materials() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e3().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_vless_e3().to_owned(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id()
            }),
        };

        let req = build_add_inbound_request(&endpoint).unwrap();
        let inbound = req.inbound.unwrap();
        assert_eq!(inbound.tag, xp_test_fixtures::label_vless_e3());

        let receiver_tm = inbound.receiver_settings.unwrap();
        assert_eq!(receiver_tm.r#type, TYPE_PROXYMAN_RECEIVER_CONFIG);
        let receiver: xray::app::proxyman::ReceiverConfig = decode_typed(&receiver_tm);
        assert_eq!(receiver.port_list.unwrap().range[0].from, 443);

        let stream = receiver.stream_settings.unwrap();
        assert_eq!(stream.protocol_name, "tcp");
        assert_eq!(stream.security_type, TYPE_REALITY_SECURITY_CONFIG);
        assert_eq!(stream.security_settings.len(), 1);
        let socket_settings = stream.socket_settings.unwrap();
        assert_eq!(socket_settings.tcp_keep_alive_idle, 300);
        assert_eq!(socket_settings.tcp_keep_alive_interval, 30);
        assert_eq!(socket_settings.tcp_user_timeout, 10_000);

        let reality_tm = &stream.security_settings[0];
        assert_eq!(reality_tm.r#type, TYPE_REALITY_SECURITY_CONFIG);
        let reality: xray::transport::internet::reality::Config = decode_typed(reality_tm);
        assert_eq!(
            reality.dest,
            xp_test_fixtures::endpoint_reality()["dest"]
                .as_str()
                .unwrap()
        );
        assert_eq!(reality.fingerprint, "chrome");
        assert_eq!(
            reality.private_key,
            vec![0u8; crate::protocol::REALITY_X25519_PRIVATE_KEY_LEN_BYTES]
        );
        assert_eq!(reality.short_ids.len(), 1);
        assert_eq!(hex::encode(&reality.short_ids[0]), "0123456789abcdef");

        let proxy_tm = inbound.proxy_settings.unwrap();
        assert_eq!(proxy_tm.r#type, TYPE_VLESS_INBOUND_CONFIG);
        let proxy: xray::proxy::vless::inbound::Config = decode_typed(&proxy_tm);
        assert_eq!(proxy.clients.len(), 0);
        assert_eq!(proxy.decryption, "none");
    }

    #[test]
    fn build_add_inbound_request_vless_xhttp_uses_splithttp_transport() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e3().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_vless_e3().to_owned(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
                "transport": "xhttp"
            }),
        };

        let req = build_add_inbound_request(&endpoint).unwrap();
        let inbound = req.inbound.unwrap();
        let receiver: xray::app::proxyman::ReceiverConfig =
            decode_typed(&inbound.receiver_settings.unwrap());
        let stream = receiver.stream_settings.unwrap();
        assert_eq!(stream.protocol_name, "splithttp");
        assert_eq!(stream.security_type, TYPE_REALITY_SECURITY_CONFIG);
        assert_eq!(stream.transport_settings.len(), 1);

        let transport = &stream.transport_settings[0];
        assert_eq!(transport.protocol_name, "splithttp");
        let settings = transport.settings.as_ref().unwrap();
        assert_eq!(settings.r#type, TYPE_SPLITHTTP_TRANSPORT_CONFIG);
        let xhttp: xray::transport::internet::splithttp::Config = decode_typed(settings);
        assert_eq!(xhttp.path, VLESS_XHTTP_PATH);
        assert_eq!(xhttp.mode, "stream-one");
    }

    #[test]
    fn build_add_inbound_request_ss2022_sets_method_server_psk_and_udp() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e4().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_ss_e4().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: serde_json::json!({
                "method": "2022-blake3-aes-128-gcm",
                "server_psk_b64": xp_test_fixtures::endpoint_server_psk_b64()
            }),
        };

        let req = build_add_inbound_request(&endpoint).unwrap();
        let inbound = req.inbound.unwrap();
        assert_eq!(inbound.tag, xp_test_fixtures::label_ss_e4());

        let receiver_tm = inbound.receiver_settings.unwrap();
        assert_eq!(receiver_tm.r#type, TYPE_PROXYMAN_RECEIVER_CONFIG);
        let receiver: xray::app::proxyman::ReceiverConfig = decode_typed(&receiver_tm);
        assert_eq!(receiver.port_list.unwrap().range[0].from, 8388);
        let stream = receiver.stream_settings.unwrap();
        let socket_settings = stream.socket_settings.unwrap();
        assert_eq!(socket_settings.tcp_keep_alive_idle, 300);
        assert_eq!(socket_settings.tcp_keep_alive_interval, 30);
        assert_eq!(socket_settings.tcp_user_timeout, 10_000);

        let proxy_tm = inbound.proxy_settings.unwrap();
        assert_eq!(proxy_tm.r#type, TYPE_SS2022_MULTIUSER_SERVER_CONFIG);
        let proxy: xray::proxy::shadowsocks_2022::MultiUserServerConfig = decode_typed(&proxy_tm);
        assert_eq!(proxy.method, "2022-blake3-aes-128-gcm");
        assert_eq!(proxy.key, "AAAAAAAAAAAAAAAAAAAAAA==");
        assert_eq!(
            proxy.network,
            vec![
                xray::common::net::Network::Tcp as i32,
                xray::common::net::Network::Udp as i32
            ]
        );
        assert_eq!(proxy.users.len(), 0);
    }

    #[test]
    fn build_add_user_operation_ss2022_rejects_method_mismatch() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::label_e2().to_owned(),
            node_id: xp_test_fixtures::subscription_node_n1().to_owned(),
            tag: xp_test_fixtures::label_ss_e2().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: serde_json::json!({
                "method": "2022-blake3-aes-256-gcm",
                "server_psk_b64": xp_test_fixtures::endpoint_server_psk_b64()
            }),
        };

        let email = "m:u1::e2";
        let user_psk_b64 = xp_test_fixtures::endpoint_user_psk_b64();
        let err = build_add_user_operation(&endpoint, email, None, Some(user_psk_b64)).unwrap_err();
        assert!(format!("{err}").contains("ss2022 method must be"));
    }
}
