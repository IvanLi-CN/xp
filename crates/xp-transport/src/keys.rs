//! Decoders for the key material an outbound spec carries.
//!
//! The dial path and the configuration writers need the same answer. A pool that refuses
//! material the document accepted leaves the device without a tunnel on every start, so both
//! sides decode through these two functions instead of each judging the strings itself.

use xp_proxy_core::ss2022::{PSK_LEN, decode_psk_b64};

/// Decoded REALITY client material: the two keys and the short id.
pub struct RealityMaterial {
    pub public_key: [u8; 32],
    pub private_key: [u8; 32],
    pub short_id: Vec<u8>,
}

/// Decodes the REALITY client material: both 32-byte keys and the short id.
pub fn reality_material(
    server_public_key: &str,
    private_key: &str,
    short_id: &str,
) -> Result<RealityMaterial, String> {
    let decode = |value: &str| -> Result<[u8; 32], String> {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|error| error.to_string())?
            .try_into()
            .map_err(|_| "REALITY key must contain exactly 32 bytes".to_owned())
    };
    let public_key = decode(server_public_key)?;
    let private_key = decode(private_key)?;
    let short_id =
        hex::decode(short_id.trim_start_matches("0x")).map_err(|error| error.to_string())?;
    // The session id builder refuses more than eight bytes, so accepting a longer id here
    // would let a document validate and then fail every handshake.
    if short_id.len() > 8 {
        return Err("REALITY short id must contain at most 8 bytes".to_owned());
    }
    Ok(RealityMaterial {
        public_key,
        private_key,
        short_id,
    })
}

/// Decodes the SS2022 PSKs.
///
/// `2022-blake3-aes-128-gcm` is the only method served and its keys are 16 bytes, so the
/// decoder rejects both a wrong encoding and another method's material.
pub fn ss2022_material(
    server_psk: &str,
    user_psk: &str,
) -> Result<([u8; PSK_LEN], [u8; PSK_LEN]), String> {
    Ok((decode_psk_b64(server_psk)?, decode_psk_b64(user_psk)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn rejects_a_short_id_longer_than_the_handshake_allows() {
        let error = match reality_material(KEY, KEY, "001122334455667788") {
            Ok(_) => panic!("nine bytes must be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("short id"), "{error}");
        reality_material(KEY, KEY, "0011223344556677").expect("eight bytes");
    }
}
