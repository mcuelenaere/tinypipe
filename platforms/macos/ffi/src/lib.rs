//! Swift FFI surface for the macOS app.
//!
//! Keeps the bridge intentionally flat: opaque `Agent` (Swift never sees the
//! Rust struct's layout), and everything else is `String` / `bool` /
//! result-via-string. Swift parses the simple things; no enum bridging.
//!
//! The whole crate IS the swift-bridge — there's no feature gate because
//! it's macOS-only and consumers opt in by listing this crate as a
//! dependency. The [`swift_bridge::bridge`] macro generates `extern "C"`
//! stubs on the Rust side; [`build.rs`] writes the matching Swift wrappers
//! into `generated/` so [`examples/build-macos-package.rs`] can package
//! them into the `TinypipeCore` Swift Package the Xcode project consumes.
//!
//! This crate isn't in the workspace's `default-members`, so a
//! `cargo build --workspace` from a non-macOS host (or one without swiftc)
//! skips it cleanly.

// The macro-generated `extern "Rust"` block trips a handful of style lints
// that we have no way to fix without monkey-patching the macro output.
#![allow(clippy::unnecessary_cast)]

mod logger;

use std::net::Ipv6Addr;

use std::path::PathBuf;

use tinypipe_core::{
    is_usb_link_local, Agent, AgentStateKind, AgentStateView, Candidate, KeyringStore,
};
use tokio::sync::mpsc;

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
        fn new(initial_log_filter: &str) -> AgentHandle;

        #[swift_bridge(swift_name = "stateKind")]
        fn state_kind(&self) -> String;

        #[swift_bridge(swift_name = "deviceSerial")]
        fn device_serial(&self) -> String;

        #[swift_bridge(swift_name = "deviceMac")]
        fn device_mac(&self) -> String;

        #[swift_bridge(swift_name = "deviceInterface")]
        fn device_interface(&self) -> String;

        #[swift_bridge(swift_name = "lastMessage")]
        fn last_message(&self) -> String;

        #[swift_bridge(swift_name = "allowDevice")]
        fn allow_device(&self, device_id: &str) -> String;

        #[swift_bridge(swift_name = "forgetDevice")]
        fn forget_device(&self) -> String;

        #[swift_bridge(swift_name = "setAutostart")]
        fn set_autostart(&self, enabled: bool) -> String;

        #[swift_bridge(swift_name = "isAutostartEnabled")]
        fn is_autostart_enabled(&self) -> bool;

        #[swift_bridge(swift_name = "setLogFilter")]
        fn set_log_filter(&self, spec: &str) -> String;

        #[swift_bridge(swift_name = "addCandidate")]
        fn add_candidate(
            &self,
            scope_id: u32,
            peer: &str,
            device_id: &str,
            tcp_port: u16,
            interface: &str,
        ) -> String;

        #[swift_bridge(swift_name = "pendingDropDragId")]
        fn pending_drop_drag_id(&self) -> u32;

        #[swift_bridge(swift_name = "pendingDropFileNames")]
        fn pending_drop_file_names(&self) -> String;

        #[swift_bridge(swift_name = "pendingDropTotalBytes")]
        fn pending_drop_total_bytes(&self) -> u64;

        #[swift_bridge(swift_name = "setFileDestination")]
        fn set_file_destination(&self, drag_id: u32, dir: &str) -> String;

        #[swift_bridge(swift_name = "rejectDrag")]
        fn reject_drag(&self, drag_id: u32) -> String;

        #[swift_bridge(swift_name = "transfersTsv")]
        fn transfers_tsv(&self) -> String;

        #[swift_bridge(swift_name = "stateVersion")]
        fn state_version(&self) -> u64;

        #[swift_bridge(swift_name = "waitForState")]
        fn wait_for_state(&self, last_version: u64) -> u64;

        #[swift_bridge(swift_name = "wakeStateWaiters")]
        fn wake_state_waiters(&self);

        fn shutdown(self);
    }
}

/// Newtype wrapping the real [`Agent`]. The bridge macro needs methods on a
/// type by name; using a wrapper keeps the swift-bridge module from picking
/// up unrelated impls on `Agent`.
///
/// `candidate_tx` is held so [`Self::add_candidate`] (called by Swift's
/// `Discovery` class when `NWBrowser`/`DNSServiceBrowse` resolves a new
/// KVM device) can push into the same channel the agent's supervisor is
/// pulling from. Capacity 32 — plenty for typical discovery rates; we
/// drop on overflow rather than block Swift's discovery queue.
pub struct AgentHandle {
    inner: Option<Agent>,
    candidate_tx: mpsc::Sender<Candidate>,
}

impl AgentHandle {
    /// `initial_log_filter` is the EnvFilter spec Swift wants the
    /// subscriber installed with — typically the user's persisted UI
    /// selection. Empty string = "no override", which falls back to
    /// `RUST_LOG` or the built-in default. See [`logger::install`].
    pub fn new(initial_log_filter: &str) -> AgentHandle {
        // Route tracing → os_log BEFORE `Agent::start()` runs its own
        // `try_init` on a stderr fmt subscriber (which would otherwise
        // win the race + black-hole logs in the LSUIElement app).
        logger::install(initial_log_filter);
        // The supervisor pulls candidates from `rx`; Swift pushes into
        // `tx` via `add_candidate`. No in-Rust discovery on macOS —
        // it's all driven by Swift's `Discovery` going through
        // `mDNSResponder` (the firewall-whitelisted system service).
        let (tx, rx) = mpsc::channel::<Candidate>(32);
        let store = Box::new(KeyringStore::new());
        AgentHandle {
            inner: Some(Agent::start_with(store, Some(rx))),
            candidate_tx: tx,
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

    /// The device's USB NIC MAC for the allow prompt; empty when unknown.
    pub fn device_mac(&self) -> String {
        self.with_state(|s| s.device_mac.clone().unwrap_or_default())
    }

    /// The interface the device was found on, for the allow prompt; empty
    /// when unknown.
    pub fn device_interface(&self) -> String {
        self.with_state(|s| s.device_interface.clone())
    }

    pub fn last_message(&self) -> String {
        self.with_state(|s| s.last_message.clone().unwrap_or_default())
    }

    /// The user allowed `device_id` (the prompt, or the menu fallback).
    /// Empty string on success, else the error.
    pub fn allow_device(&self, device_id: &str) -> String {
        match self.inner.as_ref().unwrap().allow_device(device_id) {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    /// Forget the current device and drop its session. Empty string on
    /// success, else the error.
    pub fn forget_device(&self) -> String {
        match self.inner.as_ref().unwrap().forget_device() {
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

    // ─── Dropped-file destinations ──────────────────────────────────────────
    //
    // Core surfaces a dropped drag and waits; the policy (prompt, remember,
    // "don't ask again") is Swift's. See `tinypipe_core::drag`.

    /// `drag_id` of the drop waiting for a destination, or `0` when none is —
    /// real ids start at 1, so `0` is an unambiguous "nothing pending".
    pub fn pending_drop_drag_id(&self) -> u32 {
        self.with_state(|s| s.pending_destination.as_ref().map_or(0, |p| p.drag_id))
    }

    /// The pending drop's file names, newline-separated (empty when none).
    ///
    /// Safe to split on `\n`: these names are already sanitized, and
    /// `tinypipe_core::sanitize_file_name` rejects control characters — so a
    /// name can never contain a newline.
    pub fn pending_drop_file_names(&self) -> String {
        self.with_state(|s| {
            s.pending_destination
                .as_ref()
                .map(|p| p.file_names.join("\n"))
                .unwrap_or_default()
        })
    }

    /// Total uncompressed bytes the pending drop will transfer, for the prompt.
    pub fn pending_drop_total_bytes(&self) -> u64 {
        self.with_state(|s| s.pending_destination.as_ref().map_or(0, |p| p.total_bytes))
    }

    /// Answer the prompt: land drop `drag_id`'s files in `dir`, which must
    /// already exist. Empty string on success, else the error.
    pub fn set_file_destination(&self, drag_id: u32, dir: &str) -> String {
        match self
            .inner
            .as_ref()
            .unwrap()
            .set_file_destination(drag_id, PathBuf::from(dir))
        {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    /// Decline drop `drag_id`; nothing is transferred.
    pub fn reject_drag(&self, drag_id: u32) -> String {
        match self.inner.as_ref().unwrap().reject_drag(drag_id) {
            Ok(()) => String::new(),
            Err(e) => format!("{e}"),
        }
    }

    /// Transfers in flight, one per line, as
    /// `stream_id \t direction \t label \t done \t total`.
    ///
    /// Tab/newline separated rather than a bridged struct array, matching the
    /// flat style of the rest of this bridge. Unambiguous for the same reason as
    /// [`Self::pending_drop_file_names`]: a label is a sanitized file name or a
    /// MIME type, neither of which can contain a tab or a newline.
    ///
    /// Poll this from a timer — progress moves once per frame, far too often for
    /// the `waitForState` push channel (see `tinypipe_core::progress`).
    pub fn transfers_tsv(&self) -> String {
        let mut out = String::new();
        for t in self.inner.as_ref().unwrap().transfers() {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                t.stream_id,
                t.direction.as_str(),
                t.label,
                t.done,
                t.total
            ));
        }
        out
    }

    /// Swap the live `tracing` filter for the spec string. Empty string
    /// on success, error message on parse failure. Used by Swift's
    /// Settings → Logging UI to flip verbosity at runtime without
    /// restarting the agent.
    ///
    /// `&self` is unused (the filter handle lives in a `OnceLock`),
    /// but bridging through `AgentHandle` keeps the Swift call site
    /// consistent with every other action.
    pub fn set_log_filter(&self, spec: &str) -> String {
        let _ = &self.inner; // tie to handle lifetime for API consistency
        match logger::set_filter(spec) {
            Ok(()) => String::new(),
            Err(e) => e,
        }
    }

    /// Push a discovered KVM candidate from Swift's `Discovery` into
    /// the supervisor. Empty string on success; error message on bad
    /// address / closed channel.
    ///
    /// `peer` is the bare IPv6 string with no scope suffix
    /// (e.g. `"fe80::02ab:cdff:fe12:3456"`). The interface index goes
    /// in `scope_id` separately, and its name (`"en7"`, for the allow
    /// prompt) in `interface`. We filter to `fe80::/10` here — any
    /// non-link-local advertisement is silently dropped, since the
    /// relay only binds to its USB-side link-local address.
    pub fn add_candidate(
        &self,
        scope_id: u32,
        peer: &str,
        device_id: &str,
        tcp_port: u16,
        interface: &str,
    ) -> String {
        let parsed: Ipv6Addr = match peer.parse() {
            Ok(a) => a,
            Err(e) => return format!("bad peer address {peer:?}: {e}"),
        };
        if !is_usb_link_local(&parsed) {
            // Not USB-side; advertisement came in over LAN/Wi-Fi.
            // Treat as success (no point spamming an error) but skip.
            return String::new();
        }
        let candidate = Candidate {
            scope_id,
            peer: parsed,
            device_id: device_id.to_string(),
            tcp_port,
            interface: interface.to_string(),
        };
        match self.candidate_tx.try_send(candidate) {
            Ok(()) => String::new(),
            // Drop on overflow — the next browser update will retry.
            Err(mpsc::error::TrySendError::Full(_)) => String::new(),
            Err(mpsc::error::TrySendError::Closed(_)) => "candidate channel closed".to_string(),
        }
    }

    /// Current state version. Pass the result to `wait_for_state` to block
    /// until the next mutation; pair it with an initial snapshot so the
    /// observer can't miss an update that fires between read + park.
    pub fn state_version(&self) -> u64 {
        self.inner.as_ref().unwrap().state_version()
    }

    /// Block the calling thread until the agent state version exceeds
    /// `last_version`. Returns the new version, or `0` once the agent has
    /// been shut down (a sentinel — Swift treats it as "stop observing").
    ///
    /// Intended for a dedicated Swift background `Task.detached`; the
    /// caller hops to the main actor and re-reads `state_kind` etc. on each
    /// wakeup.
    pub fn wait_for_state(&self, last_version: u64) -> u64 {
        self.inner.as_ref().unwrap().wait_for_state(last_version)
    }

    /// Unblock every thread currently parked in `wait_for_state` so they
    /// can release their handles. Called from Swift's `AgentObservable`
    /// deinit before `shutdown`.
    pub fn wake_state_waiters(&self) {
        self.inner.as_ref().unwrap().wake_state_waiters();
    }

    pub fn shutdown(mut self) {
        if let Some(inner) = self.inner.take() {
            inner.shutdown();
        }
    }
}

impl Default for AgentHandle {
    fn default() -> Self {
        Self::new("")
    }
}
