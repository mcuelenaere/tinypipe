//! NACK reason codes (§4.1) and the crate's error type.

use thiserror::Error;

/// Single-byte reason carried in a NACK frame's encrypted payload (when AUTH)
/// or cleartext payload (when UNAUTH).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum NackReason {
    /// Handshake HMAC verification failed.
    BadHmac = 1,
    /// Handshake AUTH was not received within 60 s of HELLO.
    Timeout = 2,
    /// Malformed frame, wrong state, unknown opcode, version mismatch.
    Protocol = 3,
    /// Server-side regenerated the token; agent must re-handshake.
    TokenRotated = 4,
    /// AEAD `Open` returned an error.
    DecryptFailed = 5,
    /// Exceeded the 256 KiB per-message or 64 KiB per-representation cap.
    MessageTooLarge = 6,
    /// Message contained `mime_id = 0x00` or an oversized literal.
    BadMime = 7,
}

impl NackReason {
    /// Parse a wire byte into a known reason, or `None` for unknown values.
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::BadHmac),
            2 => Some(Self::Timeout),
            3 => Some(Self::Protocol),
            4 => Some(Self::TokenRotated),
            5 => Some(Self::DecryptFailed),
            6 => Some(Self::MessageTooLarge),
            7 => Some(Self::BadMime),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Crate-wide error. Variants carrying a [`NackReason`] indicate the caller
/// should emit a NACK frame on the wire.
#[derive(Error, Debug)]
pub enum Error {
    /// A frame violated the on-wire layout (size, reserved bit, payload_len cap).
    #[error("frame: {0}")]
    Frame(&'static str),

    /// A HELLO payload was malformed or missing the JKVM magic.
    #[error("hello: {0}")]
    Hello(&'static str),

    /// The HMAC-SHA256 length, nonce length, or token length was wrong.
    #[error("handshake: {0}")]
    Handshake(&'static str),

    /// A representation field was malformed or exceeded a limit. Carries the
    /// NACK reason the caller should emit.
    #[error("clipboard write [{reason:?}]: {msg}")]
    Nack {
        reason: NackReason,
        msg: &'static str,
    },

    /// HKDF expand failed (only possible for absurd output lengths — we always
    /// use 32 bytes, so this should not occur in practice).
    #[error("hkdf: {0}")]
    Hkdf(&'static str),

    /// AEAD seal/open failure.
    #[error("aead: {0}")]
    Aead(&'static str),

    /// Token base32 decode or length error.
    #[error("token: {0}")]
    Token(&'static str),

    /// Compression encode/decode error.
    #[error("compression: {0}")]
    Compression(&'static str),
}

impl Error {
    /// Convenience constructor for NACK-able errors.
    pub fn nack(reason: NackReason, msg: &'static str) -> Self {
        Self::Nack { reason, msg }
    }

    /// Returns the NACK reason a caller should emit, if any.
    pub fn nack_reason(&self) -> Option<NackReason> {
        match self {
            Self::Nack { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;
