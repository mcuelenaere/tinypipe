//! Raw RFC 1951 deflate codec for `ClipboardOfferV1::InlineData` and
//! `ClipboardResponseV1` payloads.
//!
//! Wire rules:
//! - "Deflate" on the wire means raw RFC 1951 (no zlib header, no gzip
//!   trailer). `flate2`'s `DeflateEncoder` / `DeflateDecoder` already produce
//!   that format — `ZlibEncoder` would not.
//! - Inflated output is hard-capped at [`MAX_INFLATED_BYTES`] (8 MiB,
//!   matching the relay's per-frame cap) to defend against zip-bomb-style
//!   payloads. Callers that want a tighter cap pass it via
//!   [`inflate_with_cap`].

use std::io::{Read, Write};

use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression as Flate2Compression};
use thiserror::Error;

/// Hard ceiling for inflated bytes — matches the relay's 8 MiB WS frame cap.
/// Inflated payloads larger than this fail with [`CompressionError::TooLarge`].
pub const MAX_INFLATED_BYTES: usize = 8 * 1024 * 1024;

#[derive(Error, Debug)]
pub enum CompressionError {
    #[error("deflate write: {0}")]
    Encode(std::io::Error),
    #[error("inflate read: {0}")]
    Decode(std::io::Error),
    #[error("inflated payload exceeds cap of {cap} bytes")]
    TooLarge { cap: usize },
}

/// Raw-deflate encode. Uses `flate2`'s default compression level (currently 6).
pub fn deflate(raw: &[u8]) -> Result<Vec<u8>, CompressionError> {
    let mut enc = DeflateEncoder::new(
        Vec::with_capacity(raw.len() / 2),
        Flate2Compression::default(),
    );
    enc.write_all(raw).map_err(CompressionError::Encode)?;
    enc.finish().map_err(CompressionError::Encode)
}

/// Raw-deflate decode with the default [`MAX_INFLATED_BYTES`] cap.
pub fn inflate(encoded: &[u8]) -> Result<Vec<u8>, CompressionError> {
    inflate_with_cap(encoded, MAX_INFLATED_BYTES)
}

/// Raw-deflate decode with a caller-supplied cap. Use this when the consumer
/// has its own size budget (e.g. `ClipboardOfferV1` inline limit of 64 KiB).
pub fn inflate_with_cap(encoded: &[u8], cap: usize) -> Result<Vec<u8>, CompressionError> {
    let mut dec = DeflateDecoder::new(encoded);
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        let n = dec.read(&mut buf).map_err(CompressionError::Decode)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > cap {
            return Err(CompressionError::TooLarge { cap });
        }
        out.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_short_text() {
        let raw = b"hello world".repeat(100);
        let enc = deflate(&raw).unwrap();
        assert!(
            enc.len() < raw.len(),
            "expected compression on repetitive input"
        );
        let back = inflate(&enc).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn roundtrip_empty() {
        let enc = deflate(b"").unwrap();
        assert_eq!(inflate(&enc).unwrap(), b"");
    }

    #[test]
    fn inflate_caps_output() {
        // 1 KiB of zeros compresses to a handful of bytes but inflates to 1 KiB.
        let raw = vec![0u8; 1024];
        let enc = deflate(&raw).unwrap();
        let err = inflate_with_cap(&enc, 512).unwrap_err();
        assert!(matches!(err, CompressionError::TooLarge { cap: 512 }));
    }

    #[test]
    fn inflate_rejects_garbage() {
        let err = inflate(&[0xFF; 64]).unwrap_err();
        assert!(matches!(err, CompressionError::Decode(_)));
    }
}
