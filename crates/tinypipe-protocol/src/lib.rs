//! tinypipe-protocol: shared wire-protocol primitives for the JetKVM clipboard relay.
//!
//! As of the CDC-NCM migration this crate is intentionally bare:
//!
//! - [`token`] — 256-bit pairing token codec (base32, hyphen-grouped display).
//!
//! The protobuf-encoded `Envelope` / `Hello` / `ClipboardOfferV1` /
//! `ClipboardRequestV1` / `ClipboardResponseV1` messages, plus MIME validation
//! and deflate helpers, land in Phase 1 of the migration. Until then,
//! `tinypipe-core::agent` is a stub.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod token;

pub use token::{decode_token, format_token_for_display, generate_token, TokenError, TOKEN_LEN};
