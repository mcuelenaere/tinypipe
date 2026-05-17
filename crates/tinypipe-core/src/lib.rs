//! tinypipe-core: the agent runtime.
//!
//! This crate owns the host-side I/O for the JetKVM clipboard channel:
//! HID enumeration + read/write, the UNAUTH→AUTH state machine that drives the
//! handshake, the per-frame fragmentation/reassembly bridge to
//! [`tinypipe_protocol`], the OS clipboard, secret storage, and autostart.
//!
//! For step 2 of the build plan this is intentionally minimal: just enough HID
//! glue and handshake logic for the `smoke` example to talk to a real JetKVM.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod agent;
pub mod autostart;
pub mod clipboard;
pub mod config;
pub mod hid;
pub mod runtime;
pub mod secrets;
pub mod session;

#[cfg(feature = "swift")]
mod swift_bridge;

pub use agent::{Agent, AgentError, AgentStateKind, AgentStateView};
pub use clipboard::{ClipboardBridge, ClipboardError, WatcherHandle};
pub use config::{Config, ConfigError};
pub use hid::{
    discover_jetkvm, open_jetkvm, HidConn, HidError, JetKvmInfo, JETKVM_USAGE, JETKVM_USAGE_PAGE,
};
pub use runtime::{run_blocking, ConnState, RuntimeConfig, RuntimeEvent, RuntimeExitReason};
pub use secrets::{KeyringStore, TokenStore, TokenStoreError};
pub use session::{handshake, handshake_with_timeout, SessionError};
