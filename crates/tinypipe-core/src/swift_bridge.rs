//! Swift FFI surface (gated by the `swift` feature).
//!
//! Keep the bridge intentionally flat: opaque `Agent` (Swift never sees the
//! Rust struct's layout), and everything else is `String` / `bool` /
//! result-via-string. Swift parses the simple things; no enum bridging.
//!
//! This module is only compiled when the `swift` Cargo feature is enabled
//! (the default workspace build skips it), and the [`swift_bridge::bridge`]
//! macro generates `extern "C"` stubs on the Rust side plus Swift sources on
//! the build-script side. The corresponding Swift sources land under
//! `crates/tinypipe-core/generated/` — see `build.rs`.

// The macro-generated `extern "Rust"` block trips a handful of style lints
// that we have no way to fix without monkey-patching the macro output.
#![allow(clippy::unnecessary_cast)]

use crate::agent::{Agent, AgentStateKind, AgentStateView};

/// Encode an [`AgentStateView`] as a plain string. Swift parses with a small
/// switch — see `TinypipeApp/Sources/AgentObservable.swift` (added in a
/// follow-up commit).
fn state_kind_label(kind: &AgentStateKind) -> &'static str {
    match kind {
        AgentStateKind::Absent => "absent",
        AgentStateKind::Pairing => "pairing",
        AgentStateKind::Connecting => "connecting",
        AgentStateKind::Authenticated => "authenticated",
        AgentStateKind::Transient => "transient",
    }
}

// Bridge surface for Swift. Each method maps to an Objective-C-style
// selector on the Swift side; the `#[swift_bridge(swift_name = "...")]`
// attributes give them idiomatic camelCase names.
//
// Method documentation lives on the `AgentHandle` impl below, since
// swift-bridge's macro doesn't accept doc comments inside the `mod ffi`
// block. (Tracked upstream: rust-bakery/swift-bridge issue tracker.)
#[swift_bridge::bridge]
mod ffi {
    extern "Rust" {
        type AgentHandle;

        #[swift_bridge(init)]
        fn new() -> AgentHandle;

        #[swift_bridge(swift_name = "stateKind")]
        fn state_kind(&self) -> String;

        #[swift_bridge(swift_name = "deviceSerial")]
        fn device_serial(&self) -> String;

        #[swift_bridge(swift_name = "lastMessage")]
        fn last_message(&self) -> String;

        #[swift_bridge(swift_name = "submitToken")]
        fn submit_token(&self, base32: &str) -> String;

        #[swift_bridge(swift_name = "forgetToken")]
        fn forget_token(&self) -> String;

        #[swift_bridge(swift_name = "setAutostart")]
        fn set_autostart(&self, enabled: bool) -> String;

        #[swift_bridge(swift_name = "isAutostartEnabled")]
        fn is_autostart_enabled(&self) -> bool;

        fn shutdown(self);
    }
}

/// Newtype wrapping the real [`Agent`]. The bridge macro needs methods on a
/// type by name; using a wrapper keeps the swift-bridge module from picking
/// up unrelated impls on `Agent`.
pub struct AgentHandle {
    inner: Option<Agent>,
}

impl AgentHandle {
    pub fn new() -> AgentHandle {
        AgentHandle {
            inner: Some(Agent::start()),
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&AgentStateView) -> R) -> R {
        // `inner` is only `None` after `shutdown(self)` consumes the handle,
        // so any in-flight method call sees `Some`.
        f(&self
            .inner
            .as_ref()
            .expect("AgentHandle used after shutdown")
            .state())
    }

    pub fn state_kind(&self) -> String {
        self.with_state(|s| state_kind_label(&s.kind).to_string())
    }

    pub fn device_serial(&self) -> String {
        self.with_state(|s| s.device_serial.clone())
    }

    pub fn last_message(&self) -> String {
        self.with_state(|s| s.last_message.clone().unwrap_or_default())
    }

    pub fn submit_token(&self, base32: &str) -> String {
        match self.inner.as_ref().unwrap().submit_token(base32) {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    pub fn forget_token(&self) -> String {
        match self.inner.as_ref().unwrap().forget_token() {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    pub fn set_autostart(&self, enabled: bool) -> String {
        match self.inner.as_ref().unwrap().set_autostart(enabled) {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    pub fn is_autostart_enabled(&self) -> bool {
        self.inner
            .as_ref()
            .unwrap()
            .is_autostart_enabled()
            .unwrap_or(false)
    }

    pub fn shutdown(mut self) {
        if let Some(inner) = self.inner.take() {
            inner.shutdown();
        }
    }
}

impl Default for AgentHandle {
    fn default() -> Self {
        Self::new()
    }
}
