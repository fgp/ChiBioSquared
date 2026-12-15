//! The body codec: MessagePack with named fields (proposal 5.2, decision
//! Q4). Named fields, because today's types use internally tagged enums,
//! `flatten` and untagged values, which need a self-describing format; and
//! MessagePack carries floats exactly.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// A body that couldn't be encoded or decoded.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// Encoding failed.
    #[error("encode: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    /// Decoding failed.
    #[error("decode: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

/// Encodes `value` as MessagePack with named fields.
pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, CodecError> {
    Ok(rmp_serde::to_vec_named(value)?)
}

/// Decodes a MessagePack body.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, CodecError> {
    Ok(rmp_serde::from_slice(body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    #[serde(tag = "kind")]
    enum E {
        A { x: f64 },
        B,
    }

    #[test]
    fn named_round_trip_with_tagged_enum_and_exact_float() {
        let v = vec![E::A { x: 0.1 + 0.2 }, E::B];
        let b = encode(&v).unwrap();
        assert_eq!(decode::<Vec<E>>(&b).unwrap(), v);
    }
}
