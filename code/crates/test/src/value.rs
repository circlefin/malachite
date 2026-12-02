use bytes::{Bytes, BytesMut};
use core::fmt;
use malachitebft_proto::{Error as ProtoError, Protobuf};
use serde::{Deserialize, Serialize};

use crate::proto;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Copy, Serialize, Deserialize)]
pub struct ValueId(u64);

impl ValueId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn as_u64(&self) -> u64 {
        self.0
    }
}

impl From<u64> for ValueId {
    fn from(value: u64) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:x}", self.0)
    }
}

impl Protobuf for ValueId {
    type Proto = proto::ValueId;

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn from_proto(proto: Self::Proto) -> Result<Self, ProtoError> {
        let bytes = proto
            .value
            .ok_or_else(|| ProtoError::missing_field::<Self::Proto>("value"))?;

        let len = bytes.len();
        let bytes = <[u8; 8]>::try_from(bytes.as_ref()).map_err(|_| {
            ProtoError::Other(format!(
                "Invalid value length, got {len} bytes expected {}",
                u64::BITS / 8
            ))
        })?;

        Ok(ValueId::new(u64::from_be_bytes(bytes)))
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn to_proto(&self) -> Result<Self::Proto, ProtoError> {
        Ok(proto::ValueId {
            value: Some(self.0.to_be_bytes().to_vec().into()),
        })
    }
}

/// The value to decide on
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Value {
    pub value: u64,
    pub extensions: Bytes,
}

impl Value {
    pub fn new(value: u64) -> Self {
        Self {
            value,
            extensions: Bytes::new(),
        }
    }

    pub fn id(&self) -> ValueId {
        ValueId(self.value)
    }

    pub fn size_bytes(&self) -> usize {
        std::mem::size_of_val(&self.value) + self.extensions.len()
    }
}

impl malachitebft_core_types::Value for Value {
    type Id = ValueId;

    fn id(&self) -> ValueId {
        self.id()
    }
}

impl Protobuf for Value {
    type Proto = proto::Value;

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn from_proto(proto: Self::Proto) -> Result<Self, ProtoError> {
        let bytes = proto
            .value
            .ok_or_else(|| ProtoError::missing_field::<Self::Proto>("value"))?;

        let Some((prefix, _)) = bytes.split_first_chunk::<8>() else {
            return Err(ProtoError::Other(format!(
                "Too few bytes, expected at least {}",
                u64::BITS / 8
            )));
        };
        let value = u64::from_be_bytes(*prefix);
        let extensions = bytes.slice(8..);

        Ok(Value { value, extensions })
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn to_proto(&self) -> Result<Self::Proto, ProtoError> {
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&self.value.to_be_bytes());
        bytes.extend_from_slice(&self.extensions);

        Ok(proto::Value {
            value: Some(bytes.freeze()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(payload: &[u8]) -> Result<Value, ProtoError> {
        Value::from_proto(proto::Value {
            value: Some(Bytes::copy_from_slice(payload)),
        })
    }

    #[test]
    fn from_proto_decodes_id_and_extension_tail() {
        let value = decode(&42u64.to_be_bytes()).expect("8-byte payload decodes");
        assert_eq!(value.value, 42);
        assert!(value.extensions.is_empty());

        let mut payload = 0x0102_0304_0506_0708u64.to_be_bytes().to_vec();
        payload.extend_from_slice(b"tail");
        let value = decode(&payload).expect("payload with a tail decodes");
        assert_eq!(value.value, 0x0102_0304_0506_0708);
        assert_eq!(&value.extensions[..], b"tail");

        for len in [0, 1, 7] {
            let err = decode(&vec![0; len]).expect_err("short payload is rejected");
            match err {
                ProtoError::Other(message) => {
                    assert!(
                        message.contains("Too few bytes"),
                        "unexpected error: {message}"
                    );
                }
                other => panic!("expected ProtoError::Other, got {other:?}"),
            }
        }
    }
}
