//! tinypipe-core: the agent runtime.
//!
//! Owns the host-side I/O for the JetKVM clipboard channel: discovery on
//! IPv6 link-local, the TLS-WebSocket transport, the `Envelope` state
//! machine, the clipboard bridge + offer/request driver, the OS keychain
//! token store, and the autostart plumbing.
//!
//! `unsafe` is `deny`ed at the crate root rather than `forbid`den so the
//! one libc FFI we need — `if_nametoindex` for translating an interface
//! name into a scope id — can be `#[allow]`ed locally with a safety
//! comment. Every other module stays unsafe-free.

#![deny(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod agent;
pub mod autostart;
pub mod clip_v1;
pub mod clipboard;
pub mod config;
pub mod discovery;
pub mod secrets;
pub mod transport;

pub use agent::{Agent, AgentError, AgentStateKind, AgentStateView};
pub use clip_v1::{ClipDriver, ClipV1Error};
pub use clipboard::{
    ClipboardBridge, ClipboardError, Representation, WatcherHandle, MIME_IMAGE_PNG, MIME_TEXT_HTML,
    MIME_TEXT_PLAIN, MIME_URI_LIST,
};
pub use config::{Config, ConfigError, DeviceCache};
pub use discovery::{
    Candidate, Discovery, DiscoveryConfig, DiscoveryError, JetKvmInfo, LinkLocalScanner,
    StaticScanner, SystemLinkLocalScanner, RELAY_PORT,
};
pub use secrets::{KeyringStore, TokenStore, TokenStoreError};
