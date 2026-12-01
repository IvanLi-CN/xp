//! SOCKS5-style ATYP address header shared by TCP and UDP.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use super::{
    Ss2022Error,
    codec::{get_bytes, get_u8, get_u16},
};

const ATYP_IPV4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_IPV6: u8 = 0x04;

/// Shadowsocks target address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsAddress {
    Ip(SocketAddr),
    Domain(String, u16),
}

impl From<SocketAddr> for SsAddress {
    fn from(addr: SocketAddr) -> Self {
        Self::Ip(addr)
    }
}

impl SsAddress {
    pub fn serialized_len(&self) -> usize {
        match self {
            Self::Ip(SocketAddr::V4(_)) => 7,
            Self::Ip(SocketAddr::V6(_)) => 19,
            Self::Domain(domain, _) => 4 + domain.len(),
        }
    }

    pub(crate) fn write_to(&self, out: &mut Vec<u8>) -> Result<(), Ss2022Error> {
        match self {
            Self::Ip(SocketAddr::V4(addr)) => {
                out.push(ATYP_IPV4);
                out.extend_from_slice(&addr.ip().octets());
                out.extend_from_slice(&addr.port().to_be_bytes());
            }
            Self::Ip(SocketAddr::V6(addr)) => {
                out.push(ATYP_IPV6);
                out.extend_from_slice(&addr.ip().octets());
                out.extend_from_slice(&addr.port().to_be_bytes());
            }
            Self::Domain(domain, port) => {
                let bytes = domain.as_bytes();
                let len = u8::try_from(bytes.len()).map_err(|_| Ss2022Error::InvalidAddress)?;
                if bytes.is_empty() {
                    return Err(Ss2022Error::InvalidAddress);
                }
                out.push(ATYP_DOMAIN);
                out.push(len);
                out.extend_from_slice(bytes);
                out.extend_from_slice(&port.to_be_bytes());
            }
        }
        Ok(())
    }

    /// Parse an address header and return it with the number of consumed bytes.
    pub(crate) fn read_from(buf: &[u8]) -> Result<(Self, usize), Ss2022Error> {
        let mut pos = 0;
        let atyp = get_u8(buf, &mut pos)?;
        let address = match atyp {
            ATYP_IPV4 => {
                let bytes = get_bytes(buf, &mut pos, 4)?;
                let port = get_u16(buf, &mut pos)?;
                let addr = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
                Self::Ip(SocketAddr::V4(SocketAddrV4::new(addr, port)))
            }
            ATYP_IPV6 => {
                let bytes = get_bytes(buf, &mut pos, 16)?;
                let mut octets = [0u8; 16];
                octets.copy_from_slice(bytes);
                let port = get_u16(buf, &mut pos)?;
                Self::Ip(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(octets),
                    port,
                    0,
                    0,
                )))
            }
            ATYP_DOMAIN => {
                let len = get_u8(buf, &mut pos)? as usize;
                let bytes = get_bytes(buf, &mut pos, len)?;
                let domain = std::str::from_utf8(bytes).map_err(|_| Ss2022Error::InvalidAddress)?;
                if domain.is_empty() {
                    return Err(Ss2022Error::InvalidAddress);
                }
                let port = get_u16(buf, &mut pos)?;
                Self::Domain(domain.to_string(), port)
            }
            _ => return Err(Ss2022Error::InvalidAddress),
        };
        Ok((address, pos))
    }
}
