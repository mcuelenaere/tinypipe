//! tinypipe-core: the agent runtime.
//!
//! Owns the host-side I/O for the KVM clipboard channel: discovery on
//! IPv6 link-local, the TLS-WebSocket transport, the `Envelope` state
//! machine, the clipboard bridge + offer/request driver, the OS keychain
//! token store, and the autostart plumbing.
//!
//! The crate is `unsafe`-free.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod agent;
pub mod autostart;
pub mod clip;
pub mod clipboard;
pub mod discovery;
pub mod files;
pub mod secrets;
pub mod stream;
pub mod transport;

pub use agent::{Agent, AgentError, AgentStateKind, AgentStateView};
pub use clip::ClipDriver;
pub use clipboard::{
    ClipboardBridge, ClipboardError, ClipboardSink, Representation, WatcherHandle, MIME_IMAGE_PNG,
    MIME_TEXT_HTML, MIME_TEXT_PLAIN, MIME_URI_LIST,
};
pub use discovery::{is_usb_link_local, Candidate};
pub use files::{sanitize_file_name, FileError};
pub use secrets::{KeyringStore, TokenStore, TokenStoreError};
pub use stream::{Completed, ItemMeta, Sink, Source, StreamEngine, StreamError};
