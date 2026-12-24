use super::{BITMAP_BYTES, STANDARD, zero_bitmap};
use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

pub(super) fn serialize<S>(bitmap: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&STANDARD.encode(bitmap))
}

pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    let mut decoded = STANDARD.decode(raw.as_bytes()).map_err(D::Error::custom)?;
    if decoded.len() < BITMAP_BYTES {
        decoded.resize(BITMAP_BYTES, 0);
    } else if decoded.len() > BITMAP_BYTES {
        decoded.truncate(BITMAP_BYTES);
    }
    if decoded.is_empty() {
        Ok(zero_bitmap())
    } else {
        Ok(decoded)
    }
}
