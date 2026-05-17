//! High-level [`Agent`] wrapping the lifecycle of a single connected JetKVM.
//!
//! ## State during the CDC-NCM migration (Phase 0)
//!
//! The HID-era engine (`hid` / `session` / `runtime` modules + the
//! blocking-worker-thread loop) was deleted to clear the deck for the new
//! transport. This file is currently a **stub** that preserves the public
//! Agent API surface so the macOS Swift app, Windows nwg app, and Linux GTK4
//! app keep linking. Behaviour:
//!
//! - `start()` initialises tracing and spawns nothing.
//! - `state()` returns `Pairing` if a token is stored under the placeholder
//!   serial `pending`, otherwise `Absent`. The transport / discovery layers
//!   will replace the placeholder once they land (Phase 2+).
//! - `submit_token` / `forget_token` write through to the `TokenStore`.
//! - `set_autostart` / `is_autostart_enabled` still drive the OS autostart
//!   plumbing.
//!
//! Once Phases 2–5 land, this module gets a tokio supervisor task that drives
//! Discovering → Connecting → Authenticated → Disconnected against the new
//! WebSocket relay.

use std::sync::{Arc, Mutex};

use thiserror::Error;
use tracing::info;

use tinypipe_protocol::{decode_token, TokenError, TOKEN_LEN};

use crate::autostart;
use crate::config::{Config, ConfigError};
use crate::secrets::{
    KeyringStore, TokenStore, TokenStoreError, DEFAULT_SERVICE, PENDING_SERIAL_PLACEHOLDER,
};

#[derive(Error, Debug)]
pub enum AgentError {
    #[error("keychain: {0}")]
    Keychain(#[from] TokenStoreError),
    #[error("config: {0}")]
    Config(#[from] ConfigError),
    #[error("autostart: {0}")]
    Autostart(#[from] crate::autostart::AutostartError),
    #[error("decode token: {0}")]
    DecodeToken(#[from] TokenError),
}

/// UI-facing connection state. The new transport will populate the same
/// variants the platform UIs already render.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentStateKind {
    /// No JetKVM detected on USB.
    Absent,
    /// JetKVM detected but no pairing token stored. UI shows the pair dialog.
    Pairing,
    /// Token present, attempting handshake.
    Connecting,
    /// Authenticated — bidirectional clipboard sync is live.
    Authenticated,
    /// Last-attempt failure that's expected to clear on its own. Non-fatal.
    Transient,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentStateView {
    pub kind: AgentStateKind,
    /// Discovered device serial / id, if any. Empty in the Phase-0 stub.
    pub device_serial: String,
    /// Last non-fatal message — transient errors, etc.
    pub last_message: Option<String>,
}

impl Default for AgentStateView {
    fn default() -> Self {
        Self {
            kind: AgentStateKind::Absent,
            device_serial: String::new(),
            last_message: None,
        }
    }
}

struct AgentInner {
    state: Mutex<AgentStateView>,
    token_store: Box<dyn TokenStore + Send + Sync>,
}

impl AgentInner {
    fn refresh_state(&self) {
        // Phase-0 stub: surface Pairing if anything is stored, otherwise Absent.
        // Once discovery lands, this is replaced by the supervisor task.
        let kind = match self.token_store.load(PENDING_SERIAL_PLACEHOLDER) {
            Ok(_) => AgentStateKind::Pairing,
            Err(_) => AgentStateKind::Absent,
        };
        let mut g = self.state.lock().unwrap();
        g.kind = kind;
        g.last_message = Some(
            "tinypipe is mid-migration to the CDC-NCM relay; connection logic is not implemented yet."
                .to_string(),
        );
    }
}

/// Handle to the running agent. Drop or call [`Agent::shutdown`] to stop.
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    /// Start a new agent.
    pub fn start() -> Self {
        Self::start_with_store(Box::new(KeyringStore::with_service(DEFAULT_SERVICE)))
    }

    /// Like [`Agent::start`] but uses a caller-provided token store.
    pub fn start_with_store(token_store: Box<dyn TokenStore + Send + Sync>) -> Self {
        init_default_tracing();

        let inner = Arc::new(AgentInner {
            state: Mutex::new(AgentStateView::default()),
            token_store,
        });
        inner.refresh_state();
        info!("agent started (Phase-0 stub; discovery + transport not implemented yet)");
        Agent { inner }
    }

    /// Read the current state — cheap, lock-and-copy.
    pub fn state(&self) -> AgentStateView {
        self.inner.state.lock().unwrap().clone()
    }

    /// Persist a base32 pairing token. In Phase 0 the device serial is
    /// unknown until discovery lands, so the token is stored under a fixed
    /// placeholder; Phase 5 rewires this to key by the real device id.
    pub fn submit_token(&self, base32: &str) -> Result<(), AgentError> {
        let token: [u8; TOKEN_LEN] = decode_token(base32)?;
        self.inner
            .token_store
            .store(PENDING_SERIAL_PLACEHOLDER, &token)?;
        self.inner.refresh_state();
        info!("token persisted to keychain (under pending-serial placeholder)");
        Ok(())
    }

    /// Clear the cached pending-serial token.
    pub fn forget_token(&self) -> Result<(), AgentError> {
        self.inner.token_store.forget(PENDING_SERIAL_PLACEHOLDER)?;
        self.inner.refresh_state();
        info!("token forgotten");
        Ok(())
    }

    /// Toggle the platform autostart entry.
    pub fn set_autostart(&self, enabled: bool) -> Result<(), AgentError> {
        if enabled {
            autostart::enable()?;
        } else {
            autostart::disable()?;
        }
        let mut cfg = Config::load().unwrap_or_default();
        cfg.autostart = enabled;
        cfg.save()?;
        Ok(())
    }

    /// Returns whether the agent is currently registered to start on login.
    pub fn is_autostart_enabled(&self) -> Result<bool, AgentError> {
        Ok(autostart::is_enabled()?)
    }

    /// Signal the worker to exit. Idempotent. (Phase-0 stub has no worker.)
    pub fn shutdown(self) {}
}

impl Drop for Agent {
    fn drop(&mut self) {}
}

/// Idempotent: best-effort install a `tracing-subscriber` writing to stderr
/// at `info` by default, overridable via `RUST_LOG`. We `try_init` so
/// constructing multiple [`Agent`]s (or a binary that already configured
/// its own subscriber) is harmless.
fn init_default_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
