//! Ed25519 peer identity and canonical authentication transcript for Virtual LANs.
//!
//! All signing and verification reuse `ring` (`0.17`) so neither `xp-proxy` nor
//! `xp-client` needs an extra Ed25519 crate.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use thiserror::Error;

/// Fixed 15-byte raw domain separation tag prefixed to every auth transcript.
pub const VLAN_AUTH_DOMAIN_TAG: &[u8; 15] = b"xp-vlan-auth-v1";
pub const VLAN_KEY_LEN: usize = 32;
pub const VLAN_KEY_B64_LEN: usize = 43;
pub const VLAN_NONCE_LEN: usize = 32;
pub const VLAN_SIGNATURE_LEN: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum VlanAuthError {
    #[error("random source failed")]
    RandomFailed,
    #[error("invalid Ed25519 key encoding: {0}")]
    InvalidKeyEncoding(&'static str),
    #[error("invalid Ed25519 seed")]
    InvalidSeed,
    #[error("auth transcript field exceeds u16 length: {0}")]
    FieldTooLong(&'static str),
    #[error("Ed25519 signature verification failed")]
    SignatureInvalid,
}

/// Authority context bound into every `CLIENT_AUTH` Ed25519 signature.
#[derive(Debug, Clone, Copy)]
pub struct VlanAuthContext<'a> {
    pub cluster_id: &'a str,
    pub hub_node_id: &'a str,
    pub endpoint_id: &'a str,
    pub vlan_id: &'a str,
    pub user_id: &'a str,
    pub peer_public_key: &'a [u8; VLAN_KEY_LEN],
    pub client_nonce: &'a [u8; VLAN_NONCE_LEN],
    pub server_nonce: &'a [u8; VLAN_NONCE_LEN],
}

pub fn generate_seed() -> Result<[u8; VLAN_KEY_LEN], VlanAuthError> {
    let mut seed = [0u8; VLAN_KEY_LEN];
    SystemRandom::new()
        .fill(&mut seed)
        .map_err(|_| VlanAuthError::RandomFailed)?;
    Ok(seed)
}

pub fn random_nonce() -> Result<[u8; VLAN_NONCE_LEN], VlanAuthError> {
    let mut nonce = [0u8; VLAN_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| VlanAuthError::RandomFailed)?;
    Ok(nonce)
}

pub fn encode_key_b64(key: &[u8; VLAN_KEY_LEN]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

/// Decodes a canonical 43-character unpadded base64url 32-byte key or seed.
pub fn decode_key_b64(raw: &str) -> Result<[u8; VLAN_KEY_LEN], VlanAuthError> {
    if raw.len() != VLAN_KEY_B64_LEN || !raw.is_ascii() {
        return Err(VlanAuthError::InvalidKeyEncoding(
            "must be 43 ASCII base64url characters",
        ));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| VlanAuthError::InvalidKeyEncoding("invalid unpadded base64url"))?;
    let bytes: [u8; VLAN_KEY_LEN] = decoded
        .try_into()
        .map_err(|_| VlanAuthError::InvalidKeyEncoding("must decode to 32 bytes"))?;
    if URL_SAFE_NO_PAD.encode(bytes) != raw {
        return Err(VlanAuthError::InvalidKeyEncoding(
            "non-canonical base64url encoding",
        ));
    }
    Ok(bytes)
}

pub fn public_key_from_seed(
    seed: &[u8; VLAN_KEY_LEN],
) -> Result<[u8; VLAN_KEY_LEN], VlanAuthError> {
    let key_pair =
        Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| VlanAuthError::InvalidSeed)?;
    key_pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| VlanAuthError::InvalidSeed)
}

/// Encodes the canonical transcript:
/// raw 15B domain tag + 5 u16-BE length-prefixed UTF-8 strings + 3 raw 32B fields.
pub fn build_auth_transcript(ctx: &VlanAuthContext<'_>) -> Result<Vec<u8>, VlanAuthError> {
    let fields = [
        ("cluster_id", ctx.cluster_id),
        ("hub_node_id", ctx.hub_node_id),
        ("endpoint_id", ctx.endpoint_id),
        ("vlan_id", ctx.vlan_id),
        ("user_id", ctx.user_id),
    ];
    let mut total = VLAN_AUTH_DOMAIN_TAG.len() + VLAN_KEY_LEN + VLAN_NONCE_LEN * 2;
    for (name, value) in fields {
        if value.len() > u16::MAX as usize {
            return Err(VlanAuthError::FieldTooLong(name));
        }
        total += 2 + value.len();
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(VLAN_AUTH_DOMAIN_TAG);
    for (_, value) in fields {
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(ctx.peer_public_key);
    out.extend_from_slice(ctx.client_nonce);
    out.extend_from_slice(ctx.server_nonce);
    Ok(out)
}

pub fn sign_auth_transcript(
    seed: &[u8; VLAN_KEY_LEN],
    ctx: &VlanAuthContext<'_>,
) -> Result<[u8; VLAN_SIGNATURE_LEN], VlanAuthError> {
    let transcript = build_auth_transcript(ctx)?;
    let key_pair =
        Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| VlanAuthError::InvalidSeed)?;
    let sig = key_pair.sign(&transcript);
    sig.as_ref()
        .try_into()
        .map_err(|_| VlanAuthError::SignatureInvalid)
}

pub fn verify_auth_transcript(
    ctx: &VlanAuthContext<'_>,
    signature: &[u8; VLAN_SIGNATURE_LEN],
) -> Result<(), VlanAuthError> {
    let transcript = build_auth_transcript(ctx)?;
    UnparsedPublicKey::new(&ED25519, ctx.peer_public_key)
        .verify(&transcript, signature)
        .map_err(|_| VlanAuthError::SignatureInvalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_encoding_round_trips_and_rejects_non_canonical() {
        let seed = generate_seed().expect("seed");
        let public = public_key_from_seed(&seed).expect("pubkey");
        let encoded = encode_key_b64(&public);
        assert_eq!(encoded.len(), VLAN_KEY_B64_LEN);
        assert_eq!(decode_key_b64(&encoded).expect("decode"), public);

        // Altering unused trailing base64url bits must be rejected.
        let mut bytes = [0u8; 32];
        bytes[31] = 0;
        let canonical = encode_key_b64(&bytes);
        let mut chars: Vec<char> = canonical.chars().collect();
        chars[42] = 'B';
        let non_canonical: String = chars.into_iter().collect();
        assert!(matches!(
            decode_key_b64(&non_canonical),
            Err(VlanAuthError::InvalidKeyEncoding(_))
        ));
        assert!(decode_key_b64(&format!("{canonical}=")).is_err());
    }

    #[test]
    fn transcript_layout_matches_wire_contract() {
        let pk = [0x11u8; 32];
        let cn = [0x22u8; 32];
        let sn = [0x33u8; 32];
        let ctx = VlanAuthContext {
            cluster_id: "c1",
            hub_node_id: "n2",
            endpoint_id: "ep3",
            vlan_id: "home",
            user_id: "u5",
            peer_public_key: &pk,
            client_nonce: &cn,
            server_nonce: &sn,
        };
        let transcript = build_auth_transcript(&ctx).expect("transcript");
        let mut expected = Vec::new();
        expected.extend_from_slice(b"xp-vlan-auth-v1");
        for s in ["c1", "n2", "ep3", "home", "u5"] {
            expected.extend_from_slice(&(s.len() as u16).to_be_bytes());
            expected.extend_from_slice(s.as_bytes());
        }
        expected.extend_from_slice(&pk);
        expected.extend_from_slice(&cn);
        expected.extend_from_slice(&sn);
        assert_eq!(transcript, expected);
    }

    #[test]
    fn sign_and_verify_detects_context_or_key_mismatch() {
        let seed = generate_seed().expect("seed");
        let other_seed = generate_seed().expect("other seed");
        let pk = public_key_from_seed(&seed).expect("pk");
        let other_pk = public_key_from_seed(&other_seed).expect("other pk");
        let cn = random_nonce().expect("cn");
        let sn = random_nonce().expect("sn");
        let ctx = VlanAuthContext {
            cluster_id: "cluster-a",
            hub_node_id: "node-hub",
            endpoint_id: "ep-xhttp",
            vlan_id: "office",
            user_id: "alice",
            peer_public_key: &pk,
            client_nonce: &cn,
            server_nonce: &sn,
        };
        let sig = sign_auth_transcript(&seed, &ctx).expect("sign");
        verify_auth_transcript(&ctx, &sig).expect("verify ok");

        let wrong_vlan = VlanAuthContext {
            vlan_id: "home",
            ..ctx
        };
        assert_eq!(
            verify_auth_transcript(&wrong_vlan, &sig),
            Err(VlanAuthError::SignatureInvalid)
        );
        let wrong_key = VlanAuthContext {
            peer_public_key: &other_pk,
            ..ctx
        };
        assert_eq!(
            verify_auth_transcript(&wrong_key, &sig),
            Err(VlanAuthError::SignatureInvalid)
        );
        let wrong_sig = sign_auth_transcript(&other_seed, &ctx).expect("other sign");
        assert_eq!(
            verify_auth_transcript(&ctx, &wrong_sig),
            Err(VlanAuthError::SignatureInvalid)
        );
    }
}
