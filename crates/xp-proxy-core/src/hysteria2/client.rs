//! Minimal native Hysteria2 client used by activation self-tests and endpoint probes.
//!
//! It implements the client half of the same wire contract as the listener: QUIC +
//! HTTP/3 `userpass` auth, `0x401` TCP relay streams and UDP datagrams. It is not a
//! general-purpose proxy client: no SOCKS, DNS, Happy Eyeballs or port hopping.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::task::JoinHandle;

use super::{
    Hysteria2Error, ObfsUdpSocket, TcpRequest, TcpStatus, UdpPacket, encode_vlan_stream_header,
    read_tcp_response,
};

/// Client-side connection settings.
pub struct ClientConfig {
    pub server: SocketAddr,
    /// TLS server name. Ignored by the pin and insecure verifiers.
    pub server_name: String,
    /// SHA-256 of the whole DER certificate, lowercase hex.
    pub cert_pin_sha256: Option<String>,
    /// Accept any certificate. Only the loopback activation self-test uses this.
    pub allow_insecure: bool,
    /// Marks a loopback activation self-test so its bytes stay out of quota counters.
    pub self_test: bool,
    pub obfs_password: Option<String>,
}

/// Client errors keep the protocol layer independent from `anyhow`.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("client I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC connect failed: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("QUIC connection failed: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("QUIC stream write failed: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("QUIC stream read failed: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("QUIC datagram failed: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    #[error("Hysteria2 protocol failed: {0}")]
    Protocol(#[from] Hysteria2Error),
    #[error("HTTP/3 failed: {0}")]
    H3(String),
    #[error("TLS configuration failed: {0}")]
    Tls(String),
    #[error("invalid certificate pin")]
    InvalidPin,
    #[error("Hysteria2 authentication was rejected")]
    AuthRejected,
    #[error("TCP relay was rejected: {0}")]
    TcpRejected(String),
}

/// One relayed TCP stream: QUIC send and receive halves as a plain duplex.
pub struct Hysteria2TcpStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl AsyncRead for Hysteria2TcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        tokio::io::AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for Hysteria2TcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

/// One authenticated Hysteria2 client connection.
pub struct Client {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    send_request: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    driver: JoinHandle<()>,
    self_test: bool,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.driver.abort();
        self.connection.close(0u32.into(), b"done");
    }
}

impl Client {
    /// Connects, verifies the server certificate and completes `userpass` auth.
    pub async fn connect(config: ClientConfig, auth: &str) -> Result<Self, ClientError> {
        Self::connect_with_protector(config, auth, None).await
    }

    /// Connects while protecting the underlying UDP socket before QUIC traffic leaves.
    pub async fn connect_with_protector(
        config: ClientConfig,
        auth: &str,
        socket_protector: Option<&dyn crate::socket_protect::SocketProtector>,
    ) -> Result<Self, ClientError> {
        let tls = client_tls_config(&config)?;
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
            .map_err(|error| ClientError::Tls(error.to_string()))?;
        let mut client_config = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.datagram_receive_buffer_size(Some(4 << 20));
        transport.datagram_send_buffer_size(4 << 20);
        client_config.transport_config(Arc::new(transport));

        let bind = if config.server.is_ipv4() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        };
        let std_socket = std::net::UdpSocket::bind(bind)?;
        std_socket.set_nonblocking(true)?;
        if let Some(protector) = socket_protector {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                protector.protect_fd(std_socket.as_raw_fd(), config.server.is_ipv6())?;
            }
            #[cfg(not(unix))]
            protector.protect_none()?;
        }
        let runtime = quinn::default_runtime()
            .ok_or_else(|| ClientError::Tls("no async runtime".to_string()))?;
        let mut endpoint = if let Some(password) = config.obfs_password.as_deref() {
            let socket = tokio::net::UdpSocket::from_std(std_socket)?;
            let socket = Arc::new(ObfsUdpSocket::new(socket, password));
            quinn::Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                None,
                socket,
                runtime,
            )?
        } else {
            quinn::Endpoint::new(quinn::EndpointConfig::default(), None, std_socket, runtime)?
        };
        endpoint.set_default_client_config(client_config);
        let connection = endpoint
            .connect(config.server, &config.server_name)?
            .await?;
        let (mut h3, send_request) = h3::client::new(h3_quinn::Connection::new(connection.clone()))
            .await
            .map_err(|error| ClientError::H3(error.to_string()))?;
        let driver = tokio::spawn(async move {
            let _ = h3.wait_idle().await;
        });
        let mut client = Self {
            endpoint,
            connection,
            send_request,
            driver,
            self_test: config.self_test,
        };
        client.authenticate(auth).await?;
        Ok(client)
    }

    async fn authenticate(&mut self, auth: &str) -> Result<(), ClientError> {
        let mut builder = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://hysteria/auth")
            .header("hysteria-auth", auth);
        if self.self_test {
            builder = builder.header("x-xp-self-test", "1");
        }
        let request = builder
            .body(())
            .map_err(|error| ClientError::H3(error.to_string()))?;
        let mut stream = self
            .send_request
            .send_request(request)
            .await
            .map_err(|error| ClientError::H3(error.to_string()))?;
        stream
            .finish()
            .await
            .map_err(|error| ClientError::H3(error.to_string()))?;
        let response = stream
            .recv_response()
            .await
            .map_err(|error| ClientError::H3(error.to_string()))?;
        if response.status().as_u16() != 233 {
            return Err(ClientError::AuthRejected);
        }
        Ok(())
    }

    /// Opens one `0x401` TCP relay stream to `host:port`.
    pub async fn open_tcp(&self, address: &str) -> Result<Hysteria2TcpStream, ClientError> {
        let (mut send, mut recv) = self.connection.open_bi().await?;
        let request = TcpRequest {
            address: address.to_owned(),
            padding: Vec::new(),
        };
        send.write_all(&request.encode()?).await?;
        let response = read_tcp_response(&mut recv).await?;
        if response.status != TcpStatus::Ok {
            return Err(ClientError::TcpRejected(response.message));
        }
        Ok(Hysteria2TcpStream { send, recv })
    }

    /// Opens one `0x402` Virtual LAN bidirectional stream for `vlan_id`.
    pub async fn open_vlan_stream(&self, vlan_id: &str) -> Result<Hysteria2TcpStream, ClientError> {
        let (mut send, recv) = self.connection.open_bi().await?;
        send.write_all(&encode_vlan_stream_header(vlan_id)?).await?;
        Ok(Hysteria2TcpStream { send, recv })
    }

    /// Sends one UDP relay datagram.
    pub fn send_udp(&self, packet: &UdpPacket) -> Result<(), ClientError> {
        self.connection
            .send_datagram(Bytes::from(packet.encode()?))?;
        Ok(())
    }

    /// Reads one UDP relay datagram.
    pub async fn recv_udp(&self) -> Result<UdpPacket, ClientError> {
        let datagram = self.connection.read_datagram().await?;
        Ok(UdpPacket::decode(&datagram)?)
    }

    /// Reads one raw QUIC datagram, for diagnostics and tests.
    pub async fn recv_raw_datagram(&self) -> Result<Bytes, ClientError> {
        Ok(self.connection.read_datagram().await?)
    }

    /// Closes the connection and waits briefly for the QUIC endpoint to drain.
    pub async fn close(self) {
        self.driver.abort();
        self.connection.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
    }

    /// The bound local address of the client endpoint.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.endpoint.local_addr().ok()
    }

    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }
}

fn client_tls_config(config: &ClientConfig) -> Result<rustls::ClientConfig, ClientError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = rustls::ClientConfig::builder();
    let mut tls = if config.allow_insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertVerifier))
            .with_no_client_auth()
    } else if let Some(pin) = &config.cert_pin_sha256 {
        let bytes = hex::decode(pin).map_err(|_| ClientError::InvalidPin)?;
        let pin: [u8; 32] = bytes.try_into().map_err(|_| ClientError::InvalidPin)?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier { pin }))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    tls.alpn_protocols = vec![b"h3".to_vec()];
    Ok(tls)
}

#[derive(Debug)]
struct PinVerifier {
    pin: [u8; 32],
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if digest.as_ref() == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct AnyCertVerifier;

impl ServerCertVerifier for AnyCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(unix))]
    use crate::socket_protect::SocketProtector;
    #[cfg(unix)]
    use crate::socket_protect::socket_protector_fn;

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_with_protector_fails_closed_before_sending_quic_packets() {
        let peer = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("peer bind");
        peer.set_nonblocking(true).expect("peer nonblocking");
        let server = peer.local_addr().expect("peer addr");
        let protector =
            socket_protector_fn(|_fd, _is_ipv6| Err(std::io::Error::other("protect rejected")));
        for obfs_password in [None, Some("salamander-secret".to_string())] {
            let config = ClientConfig {
                server,
                server_name: "localhost".to_string(),
                cert_pin_sha256: None,
                allow_insecure: true,
                self_test: true,
                obfs_password,
            };
            let result =
                Client::connect_with_protector(config, "alice:secret", Some(protector.as_ref()))
                    .await;
            let error = match result {
                Ok(_) => panic!("expected socket protector failure"),
                Err(error) => error,
            };
            assert!(
                matches!(&error, ClientError::Io(io_err)
                    if io_err.to_string().contains("protect rejected")),
                "unexpected error: {error}"
            );
            let mut buf = [0u8; 64];
            let recv_err = peer.recv_from(&mut buf).expect_err("no packet may be sent");
            assert_eq!(recv_err.kind(), std::io::ErrorKind::WouldBlock);
        }
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn connect_with_protector_fails_closed_before_sending_quic_packets() {
        #[derive(Debug)]
        struct RejectAll;
        impl SocketProtector for RejectAll {
            fn protect_none(&self) -> std::io::Result<()> {
                Err(std::io::Error::other("protect rejected"))
            }
        }
        let peer = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("peer bind");
        let server = peer.local_addr().expect("peer addr");
        for obfs_password in [None, Some("salamander-secret".to_string())] {
            let config = ClientConfig {
                server,
                server_name: "localhost".to_string(),
                cert_pin_sha256: None,
                allow_insecure: true,
                self_test: true,
                obfs_password,
            };
            let error = match Client::connect_with_protector(
                config,
                "alice:secret",
                Some(&RejectAll),
            )
            .await
            {
                Ok(_) => panic!("expected socket protector failure"),
                Err(error) => error,
            };
            assert!(matches!(error, ClientError::Io(_)));
        }
    }
}
