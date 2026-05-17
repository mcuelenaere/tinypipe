//! High-level [`Agent`] wrapping the lifecycle of a single connected JetKVM.
//!
//! Owns a worker thread that loops:
//! 1. discovers the device by HID Usage Page / Usage,
//! 2. loads the cached pairing token from the OS keychain,
//! 3. spawns the [`crate::clipboard::ClipboardBridge`] watcher,
//! 4. runs [`crate::runtime::run_blocking`] until the runtime exits
//!    (shutdown / token rejected),
//! 5. on token rejection, drops the cached token and goes back to step 1.
//!
//! The state of the worker is mirrored into an [`AgentStateView`] that the
//! UI (Swift on macOS, Rust on Windows / Linux) can poll cheaply. Token
//! submission, autostart toggling, and graceful shutdown are all thread-safe
//! method calls that mutate the worker's view of the world.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::unbounded;
use thiserror::Error;
use tracing::{info, warn};

use tinypipe_protocol::{decode_token, message::ClipboardWrite, TOKEN_LEN};

use crate::clipboard::{ClipboardBridge, ClipboardError, WatcherHandle};
use crate::config::{Config, ConfigError};
use crate::hid::{discover_jetkvm, HidError, JetKvmInfo};
use crate::runtime::{run_blocking, ConnState, RuntimeConfig, RuntimeEvent, RuntimeExitReason};
use crate::secrets::{KeyringStore, TokenStore, TokenStoreError};
use crate::{autostart, secrets::DEFAULT_SERVICE};

#[derive(Error, Debug)]
pub enum AgentError {
    #[error("hid: {0}")]
    Hid(#[from] HidError),
    #[error("clipboard: {0}")]
    Clipboard(#[from] ClipboardError),
    #[error("keychain: {0}")]
    Keychain(#[from] TokenStoreError),
    #[error("config: {0}")]
    Config(#[from] ConfigError),
    #[error("autostart: {0}")]
    Autostart(#[from] crate::autostart::AutostartError),
    #[error("decode token: {0}")]
    DecodeToken(#[from] tinypipe_protocol::Error),
}

/// UI-facing connection state. A coarser version of [`ConnState`] augmented
/// with reasons / device identifiers so the UI can render meaningful labels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentStateKind {
    /// No JetKVM detected on USB.
    Absent,
    /// JetKVM detected but no pairing token stored. UI should show the pair
    /// dialog with the focused text field.
    Pairing,
    /// Token present, attempting handshake.
    Connecting,
    /// AUTH state — bidirectional clipboard sync is live.
    Authenticated,
    /// Last-attempt failure that's expected to clear on its own. Non-fatal.
    Transient,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentStateView {
    pub kind: AgentStateKind,
    /// The discovered device serial, if any. Stable across one device's
    /// lifecycle, used as the keychain account.
    pub device_serial: String,
    /// Last non-fatal message — `Warning` events, transient errors, etc.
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
    shutdown: Arc<AtomicBool>,
}

impl AgentInner {
    fn set_state(&self, mutate: impl FnOnce(&mut AgentStateView)) {
        let mut g = self.state.lock().unwrap();
        let prev_kind = g.kind.clone();
        mutate(&mut g);
        // Log on kind transitions so a user watching the terminal sees what
        // the worker is doing even when no device is plugged in.
        if prev_kind != g.kind {
            info!(
                from = ?prev_kind,
                to = ?g.kind,
                device_serial = %g.device_serial,
                "agent state changed"
            );
        }
    }
}

/// Handle to the running agent. Drop or call [`shutdown`] to stop.
pub struct Agent {
    inner: Arc<AgentInner>,
    worker: Option<JoinHandle<()>>,
}

impl Agent {
    /// Start a new agent. Spawns a background worker thread that runs until
    /// [`Agent::shutdown`] is called (or the handle is dropped).
    pub fn start() -> Self {
        Self::start_with_store(Box::new(KeyringStore::with_service(DEFAULT_SERVICE)))
    }

    /// Like [`Agent::start`] but uses a caller-provided token store. Handy
    /// for tests against an [`crate::secrets::InMemoryStore`] or a custom
    /// per-flavor keychain service name.
    pub fn start_with_store(token_store: Box<dyn TokenStore + Send + Sync>) -> Self {
        init_default_tracing();

        let inner = Arc::new(AgentInner {
            state: Mutex::new(AgentStateView::default()),
            token_store,
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        let inner_clone = inner.clone();
        let worker = std::thread::Builder::new()
            .name("tinypipe-agent".into())
            .spawn(move || worker_loop(inner_clone))
            .expect("spawn agent worker thread");
        info!("agent started");
        Agent {
            inner,
            worker: Some(worker),
        }
    }

    /// Read the current state — cheap, lock-and-copy.
    pub fn state(&self) -> AgentStateView {
        self.inner.state.lock().unwrap().clone()
    }

    /// Persist a base32 pairing token for the currently-connected device.
    /// The worker picks it up on its next handshake attempt (≤ a few seconds
    /// from now). Idempotent if the token is identical to the cached one.
    pub fn submit_token(&self, base32: &str) -> Result<(), AgentError> {
        let token: [u8; TOKEN_LEN] = decode_token(base32)?;
        let serial = self.state().device_serial;
        if serial.is_empty() {
            // No device discovered yet — use the discovery RPC directly so
            // the user doesn't have to wait for the next discovery cycle.
            let info = discover_jetkvm()?;
            self.inner.token_store.store(&info.serial, &token)?;
        } else {
            self.inner.token_store.store(&serial, &token)?;
        }
        info!("token persisted to keychain");
        Ok(())
    }

    /// Clear the cached token for the connected device (or the most-recently-
    /// seen device's serial). The worker will then show `Pairing`.
    pub fn forget_token(&self) -> Result<(), AgentError> {
        let serial = self.state().device_serial;
        if serial.is_empty() {
            // No device — try discovery so we can find the right account.
            match discover_jetkvm() {
                Ok(info) => self.inner.token_store.forget(&info.serial)?,
                Err(_) => return Ok(()), // nothing to forget
            }
        } else {
            self.inner.token_store.forget(&serial)?;
        }
        info!("token forgotten");
        Ok(())
    }

    /// Toggle the platform autostart entry. Persisted to both the OS-specific
    /// mechanism (LaunchAgent / Run key / .desktop file) and the TOML config
    /// so the UI can render a consistent state.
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

    /// Signal the worker to exit and join it. Idempotent.
    pub fn shutdown(mut self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Best-effort: if the caller forgot to call shutdown(), still signal
        // the worker and detach. The worker's response to the shutdown flag
        // is fast (<= one read_poll = 200ms).
        self.inner.shutdown.store(true, Ordering::SeqCst);
        // Don't join here — Drop is implicit and the worker may be in
        // hidapi I/O. The thread will exit on its own.
    }
}

/// Idempotent: best-effort install a `tracing-subscriber` writing to stderr
/// at `info` by default, overridable via `RUST_LOG`. We `try_init` so
/// constructing multiple [`Agent`]s (or a binary that already configured
/// its own subscriber) is harmless.
fn init_default_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Worker loop: the only thread that touches HID, the clipboard, and the
/// runtime. Lives until the shutdown flag is set.
fn worker_loop(inner: Arc<AgentInner>) {
    while !inner.shutdown.load(Ordering::Relaxed) {
        match attempt_one_session(&inner) {
            Ok(SessionOutcome::ShutdownRequested) => return,
            Ok(SessionOutcome::Recoverable) => {
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                warn!(error = %e, "agent worker iteration failed");
                inner.set_state(|s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some(format!("{e}"));
                });
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

enum SessionOutcome {
    /// The shutdown flag was observed — stop the worker loop.
    ShutdownRequested,
    /// One iteration completed (no device, no token, token invalid, etc.).
    /// Caller backs off briefly and loops again.
    Recoverable,
}

fn attempt_one_session(inner: &Arc<AgentInner>) -> Result<SessionOutcome, AgentError> {
    // Discover the JetKVM. If absent, surface Absent and back off.
    let info: JetKvmInfo = match discover_jetkvm() {
        Ok(i) => i,
        Err(_) => {
            inner.set_state(|s| {
                s.kind = AgentStateKind::Absent;
                s.device_serial = String::new();
                s.last_message = None;
            });
            return Ok(SessionOutcome::Recoverable);
        }
    };

    // Resolve the token. If missing, surface Pairing and wait.
    let token = match inner.token_store.load(&info.serial) {
        Ok(t) => t,
        Err(TokenStoreError::NotFound(_)) => {
            inner.set_state(|s| {
                s.kind = AgentStateKind::Pairing;
                s.device_serial = info.serial.clone();
                s.last_message = None;
            });
            return Ok(SessionOutcome::Recoverable);
        }
        Err(e) => return Err(AgentError::Keychain(e)),
    };

    // Set up the clipboard bridge + watcher for this session.
    let bridge = Arc::new(ClipboardBridge::new()?);
    let (outbound_tx, outbound_rx) = unbounded::<ClipboardWrite>();
    let watcher: WatcherHandle = bridge.spawn_watcher(outbound_tx.clone())?;

    let mut cfg = RuntimeConfig::new(token);
    cfg.shutdown = inner.shutdown.clone();

    let inner_for_cb = inner.clone();
    let bridge_for_cb = bridge.clone();
    let serial_for_cb = info.serial.clone();
    let exit = run_blocking(cfg, outbound_rx, move |evt| match evt {
        RuntimeEvent::StateChanged(s) => {
            inner_for_cb.set_state(|view| {
                view.device_serial = serial_for_cb.clone();
                view.kind = match s {
                    ConnState::Disconnected => AgentStateKind::Absent,
                    ConnState::Connecting => AgentStateKind::Connecting,
                    ConnState::Authenticated => AgentStateKind::Authenticated,
                };
            });
        }
        RuntimeEvent::ClipboardReceived(cw) => {
            if let Err(e) = bridge_for_cb.apply(&cw) {
                warn!(error = %e, "applying inbound clipboard");
            }
        }
        RuntimeEvent::Nack(reason) => {
            inner_for_cb.set_state(|view| {
                view.last_message = Some(format!("NACK: {reason:?}"));
            });
        }
        RuntimeEvent::Warning(msg) => {
            inner_for_cb.set_state(|view| {
                view.last_message = Some(msg);
            });
        }
    });

    drop(outbound_tx);
    watcher.stop();

    match exit {
        RuntimeExitReason::Shutdown => {
            if inner.shutdown.load(Ordering::Relaxed) {
                Ok(SessionOutcome::ShutdownRequested)
            } else {
                Ok(SessionOutcome::Recoverable)
            }
        }
        RuntimeExitReason::TokenInvalid => {
            // Clear and let the next iteration surface Pairing.
            let _ = inner.token_store.forget(&info.serial);
            inner.set_state(|view| {
                view.last_message =
                    Some("JetKVM rejected the pairing token; clear and re-pair.".to_string());
            });
            Ok(SessionOutcome::Recoverable)
        }
    }
}
