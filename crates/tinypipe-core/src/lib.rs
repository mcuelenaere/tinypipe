//! tinypipe-core: the agent runtime.
//!
//! Owns the host-side I/O for the KVM transfer channel: discovery on IPv6
//! link-local ([`discovery`]), the TLS-WebSocket transport ([`transport`]), the
//! shared forward-only streaming engine ([`stream`]) and the file plumbing it
//! lands bytes through ([`files`]), the two features that ride it — clipboard
//! sync ([`clip`] + [`clipboard`]) and drag-and-drop ([`drag`]) — plus the OS
//! keychain store for each device's agent key and relay pin ([`secrets`]) and
//! the autostart plumbing ([`autostart`]). [`agent`] ties them together into
//! one supervised session.
//!
//! The crate is `unsafe`-free.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod agent;
pub mod autostart;
pub mod clip;
pub mod clipboard;
pub mod discovery;
pub mod drag;
pub mod files;
pub mod progress;
pub mod secrets;
pub mod stream;
pub mod transport;

pub use agent::{Agent, AgentError, AgentStateKind, AgentStateView};
pub use clip::ClipDriver;
pub use clipboard::{
    ClipboardBridge, ClipboardError, ClipboardSink, Representation, WatcherHandle, MIME_IMAGE_PNG,
    MIME_TEXT_HTML, MIME_TEXT_PLAIN, MIME_URI_LIST,
};
pub use discovery::{eui64_mac, is_usb_link_local, valid_device_id, Candidate};
pub use drag::{ActiveDrag, ActiveDragFile, DragDriver, DragError, PendingDrop};
pub use files::{sanitize_file_name, FileError};
pub use progress::{Direction, StreamProgress, Transfers};
pub use secrets::{KeyringStore, TokenStore, TokenStoreError};
pub use stream::{
    Completed, ItemMeta, PullDest, PullReq, PullSource, Sink, Source, StreamEngine, StreamError,
};
