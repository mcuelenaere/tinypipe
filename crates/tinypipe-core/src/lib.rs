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

pub mod clipboard;
pub mod hid;
pub mod runtime;
pub mod session;

pub use clipboard::{ClipboardBridge, ClipboardError, WatcherHandle};
pub use hid::{open_jetkvm, HidConn, HidError, JETKVM_USAGE, JETKVM_USAGE_PAGE};
pub use runtime::{run_blocking, ConnState, RuntimeConfig, RuntimeEvent};
pub use session::{handshake, handshake_with_timeout, SessionError};
