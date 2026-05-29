//! tinypipe-protocol: shared wire-protocol primitives for the JetKVM
//! clipboard relay.
//!
//! ## Layout
//!
//! - [`v1`] — `prost`-generated types from `proto/agent.proto` (the
//!   authoritative schema; vendored from the JetKVM repo).
//! - [`codec`] — thin `Envelope::encode` / `decode_envelope` helpers around
//!   `prost::Message`.
//! - [`compression`] — raw RFC 1951 deflate with a configurable decode cap
//!   (defaults to the relay's 64 KiB hard limit).
//! - [`mime`] — W3C Async Clipboard API MIME allow-list (`text/plain[;…]`,
//!   `text/html`, `image/png`, `text/uri-list`, `image/svg+xml`, `web …`).
//! - [`token`] — 256-bit base32 pairing token codec, hyphen-tolerant.
//!
//! Wire contract: every WebSocket binary frame is one `v1::Envelope` whose
//! `version` field MUST be 1. Receivers MUST reject any other value rather
//! than try to decode. The relay does not inspect the payload — it forwards
//! bytes unchanged.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

/// `prost`-generated proto3 types. Matches the `package jetkvm.agent.v1;` in
/// `proto/agent.proto`.
pub mod v1 {
    // The generated module name comes from the proto's `package` declaration:
    // `jetkvm.agent.v1` → `jetkvm.agent.v1.rs`. Include it under our `v1`
    // module so callers say `tinypipe_protocol::v1::Envelope` instead of the
    // verbose `jetkvm::agent::v1::Envelope`.
    include!(concat!(env!("OUT_DIR"), "/jetkvm.agent.v1.rs"));
}

pub mod codec;
pub mod compression;
pub mod mime;
pub mod token;

pub use codec::{decode_envelope, encode_envelope, CodecError, WIRE_VERSION};
pub use compression::{deflate, inflate, CompressionError, MAX_INFLATED_BYTES};
pub use mime::is_async_clipboard_mime;
pub use token::{decode_token, format_token_for_display, generate_token, TokenError, TOKEN_LEN};
