//! Encode / decode one `v1::Envelope` per WebSocket binary frame.
//!
//! Wire rules (see `proto/agent.proto`):
//! - Every envelope's `version` field MUST be 1. Mismatched versions fail
//!   with [`CodecError::UnsupportedVersion`].
//! - Every envelope MUST carry exactly one of the `message` oneof variants.
//!   A missing variant fails with [`CodecError::EmptyOneof`].
//! - The relay enforces a hard 64 KiB cap per WS frame; we don't duplicate
//!   that here — callers cap raw bytes (or the surrounding payload, which
//!   accounts for protobuf envelope overhead) at the WebSocket layer.

use prost::Message;
use thiserror::Error;

use crate::v1::{envelope, Envelope};

/// The only wire-version this build understands.
pub const WIRE_VERSION: u32 = 1;

#[derive(Error, Debug)]
pub enum CodecError {
    #[error("prost decode: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("prost encode: {0}")]
    Encode(#[from] prost::EncodeError),
    #[error("unsupported wire version {got} (this build speaks {expected})")]
    UnsupportedVersion { got: u32, expected: u32 },
    #[error("envelope missing the `message` oneof field")]
    EmptyOneof,
}

/// Serialize one envelope to its on-the-wire bytes.
///
/// Panics if `env.message` is `None` — the typed API of [`v1::Envelope`]
/// keeps this from happening at compile-time on the senders we control, but
/// fuzz callers should pre-check.
pub fn encode_envelope(env: &Envelope) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::with_capacity(env.encoded_len());
    env.encode(&mut buf)?;
    Ok(buf)
}

/// Decode one envelope, validating `version` and presence of the oneof.
///
/// The returned envelope always has `Some(_)` in `message`; consumers can
/// match the oneof variants directly.
pub fn decode_envelope(bytes: &[u8]) -> Result<Envelope, CodecError> {
    let env = Envelope::decode(bytes)?;
    if env.version != WIRE_VERSION {
        return Err(CodecError::UnsupportedVersion {
            got: env.version,
            expected: WIRE_VERSION,
        });
    }
    if env.message.is_none() {
        return Err(CodecError::EmptyOneof);
    }
    Ok(env)
}

/// Convenience constructor for the various oneof variants.
pub fn envelope_with(msg: envelope::Message) -> Envelope {
    Envelope {
        version: WIRE_VERSION,
        message: Some(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{Compression, Feature, Hello};

    fn hello_envelope() -> Envelope {
        envelope_with(envelope::Message::Hello(Hello {
            user_agent: "tinypipe/test".into(),
            supported_compressions: vec![Compression::None as i32, Compression::Deflate as i32],
            supported_features: vec![Feature::ClipboardV1 as i32],
        }))
    }

    #[test]
    fn hello_roundtrip() {
        let env = hello_envelope();
        let bytes = encode_envelope(&env).unwrap();
        let back = decode_envelope(&bytes).unwrap();
        assert_eq!(back.version, 1);
        let msg = back.message.unwrap();
        match msg {
            envelope::Message::Hello(h) => {
                assert_eq!(h.user_agent, "tinypipe/test");
                assert_eq!(h.supported_compressions.len(), 2);
                assert_eq!(h.supported_features.len(), 1);
            }
            other => panic!("expected Hello, got {other:?}"),
        }
    }

    #[test]
    fn decode_rejects_wrong_version() {
        let mut env = hello_envelope();
        env.version = 2;
        let bytes = encode_envelope(&env).unwrap();
        let err = decode_envelope(&bytes).unwrap_err();
        assert!(matches!(
            err,
            CodecError::UnsupportedVersion {
                got: 2,
                expected: 1
            }
        ));
    }

    #[test]
    fn decode_rejects_missing_oneof() {
        let env = Envelope {
            version: 1,
            message: None,
        };
        let bytes = encode_envelope(&env).unwrap();
        let err = decode_envelope(&bytes).unwrap_err();
        assert!(matches!(err, CodecError::EmptyOneof));
    }

    #[test]
    fn decode_rejects_garbage() {
        let err = decode_envelope(&[0xFF, 0xFF, 0xFF, 0xFF]).unwrap_err();
        assert!(matches!(err, CodecError::Decode(_)));
    }
}
