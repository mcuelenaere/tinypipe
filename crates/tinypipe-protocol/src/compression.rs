//! Per-representation compression codecs (§10).
//!
//! `encoding` byte values:
//!   `0x00` identity
//!   `0x01` raw DEFLATE (RFC 1951, **no zlib/gzip header**)
//!   `0x02` LZ4 frame format (magic `0x184D2204`)
//!
//! All other values produce `NackReason::Protocol`. Decompressed output is
//! capped at 1 MiB to defend against zip-bomb-style payloads.

use std::io::{Read, Write};

use flate2::{write::DeflateEncoder, Compression};
use lz4_flex::frame::{FrameDecoder as Lz4FrameDecoder, FrameEncoder as Lz4FrameEncoder};

use crate::message::MAX_REPRESENTATION_BYTES;
use crate::nack::{Error, NackReason, Result};

/// 1-byte codec selector for one representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Encoding {
    Identity = 0x00,
    Deflate = 0x01,
    Lz4 = 0x02,
}

impl Encoding {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::Identity),
            0x01 => Some(Self::Deflate),
            0x02 => Some(Self::Lz4),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Compress `raw` according to `enc`. For `Identity` returns the input unchanged.
pub fn apply(enc: Encoding, raw: &[u8]) -> Result<Vec<u8>> {
    match enc {
        Encoding::Identity => Ok(raw.to_vec()),
        Encoding::Deflate => {
            let mut w = DeflateEncoder::new(Vec::new(), Compression::default());
            w.write_all(raw)
                .map_err(|_| Error::Compression("deflate write"))?;
            w.finish().map_err(|_| Error::Compression("deflate finish"))
        }
        Encoding::Lz4 => {
            let mut w = Lz4FrameEncoder::new(Vec::new());
            w.write_all(raw)
                .map_err(|_| Error::Compression("lz4 write"))?;
            w.finish().map_err(|_| Error::Compression("lz4 finish"))
        }
    }
}

/// Decompress `encoded` back to raw plaintext. Caps decoded size at 1 MiB
/// (`MAX_REPRESENTATION_BYTES`).
pub fn remove(enc: Encoding, encoded: &[u8]) -> Result<Vec<u8>> {
    match enc {
        Encoding::Identity => Ok(encoded.to_vec()),
        Encoding::Deflate => {
            let r = flate2::read::DeflateDecoder::new(encoded);
            read_capped(r, MAX_REPRESENTATION_BYTES)
        }
        Encoding::Lz4 => {
            let r = Lz4FrameDecoder::new(encoded);
            read_capped(r, MAX_REPRESENTATION_BYTES)
        }
    }
}

/// Read up to `cap+1` bytes; if `cap+1` bytes are actually returned, the input
/// would exceed the cap → `NackReason::MessageTooLarge`.
fn read_capped<R: Read>(mut r: R, cap: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        let n = r
            .read(&mut buf)
            .map_err(|_| Error::Compression("decompress read"))?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > cap {
            return Err(Error::nack(
                NackReason::MessageTooLarge,
                "decoded payload exceeds 1 MiB cap",
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_passthrough() {
        let raw = b"hello".to_vec();
        let out = apply(Encoding::Identity, &raw).unwrap();
        assert_eq!(out, raw);
        let back = remove(Encoding::Identity, &out).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn deflate_roundtrip() {
        let raw = b"hello world ".repeat(200);
        let out = apply(Encoding::Deflate, &raw).unwrap();
        assert!(
            out.len() < raw.len(),
            "deflate should shrink repetitive input"
        );
        let back = remove(Encoding::Deflate, &out).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn lz4_roundtrip() {
        let raw = b"hello world ".repeat(200);
        let out = apply(Encoding::Lz4, &raw).unwrap();
        let back = remove(Encoding::Lz4, &out).unwrap();
        assert_eq!(back, raw);
    }
}
