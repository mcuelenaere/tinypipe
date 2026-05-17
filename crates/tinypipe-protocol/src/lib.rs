//! JetKVM clipboard HID protocol v1 — pure protocol, no I/O.
//!
//! Wire spec: `internal/clipboard/HID_PROTOCOL.md` in the JetKVM repo.
//! Reference Go implementation: `internal/clipboard/protocol.go`.
//!
//! This crate implements the framing layer, handshake, AEAD session, fragmentation,
//! message-layer codec, and compression codecs. It does not perform any I/O — see
//! `tinypipe-core` for the agent runtime.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod compression;
pub mod fragment;
pub mod frame;
pub mod handshake;
pub mod message;
pub mod nack;
pub mod session;
pub mod token;

pub use compression::Encoding;
pub use fragment::{fragment, Reassembled, Reassembler};
pub use frame::{Frame, Opcode, FRAME_MAX_PAYLOAD, FRAME_SIZE};
pub use handshake::{
    compute_auth_hmac, verify_auth_hmac, HelloPayload, HELLO_MAGIC, HMAC_CONTEXT, HMAC_LEN,
    NONCE_LEN, PROTOCOL_VERSION,
};
pub use message::{
    ClipboardWrite, MimeId, Representation, MAX_CLIPBOARD_WRITE_PLAINTEXT, MAX_MIME_LITERAL_LEN,
    MAX_REPRESENTATION_BYTES,
};
pub use nack::{Error, NackReason, Result};
pub use session::{Direction, Session, AEAD_OVERHEAD, MAX_MESSAGE_BYTES};
pub use token::{decode_token, format_token_for_display, generate_token, TOKEN_LEN};
