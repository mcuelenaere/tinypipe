//! tinypipe-core: the agent runtime.
//!
//! This crate owns the host-side I/O for the JetKVM clipboard channel. As of
//! the CDC-NCM migration the engine inside [`Agent`] is a stub — the
//! discovery / TLS-WebSocket transport / `Envelope` state machine land in
//! later phases. The public API ([`Agent::start`], [`Agent::state`],
//! [`Agent::submit_token`], [`Agent::forget_token`], [`Agent::set_autostart`])
//! is unchanged so the platform UIs (macOS Swift, Windows nwg, Linux GTK4)
//! keep working through the migration.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod agent;
pub mod autostart;
pub mod clip_v1;
pub mod clipboard;
pub mod config;
pub mod discovery;
pub mod secrets;
pub mod transport;

#[cfg(feature = "swift")]
mod swift_bridge;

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
