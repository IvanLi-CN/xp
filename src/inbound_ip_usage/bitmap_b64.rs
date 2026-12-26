use std::collections::BTreeMap;

use super::{BITMAP_BYTES, STANDARD, zero_bitmap};
use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

#[derive(Deserialize)]
#[serde(untagged)]
enum BitmapRepr {
    Base64(String),
    Array(Vec<u8>),
}

fn decode_bitmap(repr: BitmapRepr) -> Result<Vec<u8>, base64::DecodeError> {
    let mut decoded = match repr {
        BitmapRepr::Base64(raw) => STANDARD.decode(raw.as_bytes())?,
        BitmapRepr::Array(raw) => raw,
    };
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
    let repr = BitmapRepr::deserialize(deserializer)?;
    decode_bitmap(repr).map_err(D::Error::custom)
}

pub(super) mod map {
    use super::*;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MapRepr {
        Base64(BTreeMap<String, String>),
        Array(BTreeMap<String, Vec<u8>>),
    }

    pub(crate) fn serialize<S>(
        map: &BTreeMap<String, Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let encoded = map
            .iter()
            .map(|(node_id, bitmap)| (node_id, STANDARD.encode(bitmap)))
            .collect::<BTreeMap<_, _>>();
        encoded.serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<String, Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let repr = MapRepr::deserialize(deserializer)?;
        let mut out = BTreeMap::new();
        match repr {
            MapRepr::Base64(map) => {
                for (node_id, raw) in map {
                    out.insert(
                        node_id,
                        decode_bitmap(BitmapRepr::Base64(raw)).map_err(D::Error::custom)?,
                    );
                }
            }
            MapRepr::Array(map) => {
                for (node_id, raw) in map {
                    out.insert(
                        node_id,
                        decode_bitmap(BitmapRepr::Array(raw)).map_err(D::Error::custom)?,
                    );
                }
            }
        }
        Ok(out)
    }
}
