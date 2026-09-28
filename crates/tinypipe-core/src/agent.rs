//! High-level [`Agent`] wrapping the lifecycle of a single connected KVM device.
//!
//! ## Architecture
//!
//! `Agent::start` owns a multi-threaded tokio runtime hosting one supervisor
//! task plus, when connected, one session task per active relay connection.
//!
//! The supervisor drives the connect-loop state machine:
//!
//! ```text
//! Disconnected ──▶ Discovering ──▶ Connecting ──▶ Authenticated ──┐
//!                        ▲              │                          │
//!                        │              │                          │
//!                        └── retry ─────┴─── 401 / 403 / 503 ──────┘
//! ```
//!
//! ## State propagation — push, not poll
//!
//! State updates flow through a [`StateHub`]: a `Mutex<AgentStateView>` +
//! `Condvar` + monotonic version counter. Every supervisor mutation goes
//! through [`StateHub::update`], which bumps the version and notifies
//! waiters only when the view actually changed.
//!
//! Consumers have two reading modes:
//!
//! - **Snapshot** ([`Agent::state`]) — cheap lock-and-copy, same as before.
//! - **Wait-for-change** ([`Agent::wait_for_state`]) — blocks the calling
//!   thread until the version exceeds the caller's last-seen value, then
//!   returns the new version. The macOS app's `AgentObservable` parks a
//!   background `Task` here; SwiftUI gets event-driven updates with zero
//!   polling. Windows / Linux UIs can do the same, or stick with snapshot
//!   reads from a timer.
//!
//! ## Public surface
//!
//! The Swift / nwg / GTK4 platform UIs only consume [`Agent::state`] +
//! the imperative methods ([`Agent::submit_token`], [`Agent::forget_token`],
//! [`Agent::set_autostart`]) — plus the new [`Agent::wait_for_state`] /
//! [`Agent::state_version`] / [`Agent::wake_state_waiters`] trio for
//! push-driven UIs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, trace, warn};

use tinypipe_protocol::{decode_token, TokenError, TOKEN_LEN};

use tinypipe_protocol::v1::{envelope, stream_close, stream_open, Envelope, Feature};

use crate::autostart;
use crate::clip::{ClipDriver, StreamOpenOutcome};
use crate::clipboard::ClipboardBridge;
use crate::discovery::Candidate;
use crate::drag::{ActiveDrag, DragDriver, DragEndOutcome, DragError, PendingDrop};
use crate::progress::{StreamProgress, Transfers};
use crate::secrets::{
    KeyringStore, TokenStore, TokenStoreError, DEFAULT_SERVICE, PENDING_SERIAL_PLACEHOLDER,
};
use crate::stream::{Completed, PullReq, StreamEngine};
use crate::transport::{self, ConnSink, Connection, TransportError};

#[derive(Error, Debug)]
pub enum AgentError {
    #[error("keychain: {0}")]
    Keychain(#[from] TokenStoreError),
    #[error("autostart: {0}")]
    Autostart(#[from] crate::autostart::AutostartError),
    #[error("decode token: {0}")]
    DecodeToken(#[from] TokenError),
    #[error("agent supervisor channel closed")]
    SupervisorGone,
    #[error("drag: {0}")]
    Drag(#[from] DragError),
    #[error("no session is connected")]
    NoSession,
    #[error("the transfer did not complete")]
    TransferFailed,
}

/// UI-facing connection state. Same variants the platform UIs already render.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentStateKind {
    /// No KVM device detected on USB.
    Absent,
    /// KVM device detected but no pairing token stored.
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
    /// Discovered device id, if any. Stable across reboots; used as the
    /// keychain account.
    pub device_serial: String,
    /// Last non-fatal message — transient errors, etc.
    pub last_message: Option<String>,
    /// A drag was dropped on this machine and its files need somewhere to go.
    ///
    /// Core deliberately doesn't choose (a headless target has no dialog, and
    /// the ask-once-then-remember policy differs per platform): the platform
    /// layer watches this the same way it watches `Pairing`, and answers with
    /// [`Agent::set_file_destination`] or [`Agent::reject_drag`].
    pub pending_destination: Option<PendingDrop>,
    /// Drags the peer is holding over this machine right now.
    ///
    /// A platform with a drag proxy (macOS) watches this and raises a native OS
    /// drag while the operator is still dragging, then fulfils each file with
    /// [`Agent::fulfill_drag_file`] as the receiving app asks for it. Platforms
    /// without a proxy ignore it and keep using the folder flow above.
    pub active_drags: Vec<ActiveDrag>,
}

impl Default for AgentStateView {
    fn default() -> Self {
        Self {
            kind: AgentStateKind::Absent,
            device_serial: String::new(),
            last_message: None,
            pending_destination: None,
            active_drags: Vec::new(),
        }
    }
}

// ─── StateHub ──────────────────────────────────────────────────────────────
//
// A `Mutex<AgentStateView>` + `Condvar` + monotonic version counter. The
// supervisor publishes via `update`; UIs can either snapshot via `view`
// (cheap) or block on the next change via `wait_after` (push-style).
//
// Pure std — no tokio dep so the wait side can be called from any thread
// (e.g. a Swift `Thread` parked here forever).

struct StateHub {
    inner: Mutex<HubState>,
    cv: Condvar,
}

#[derive(Clone)]
struct HubState {
    /// Strictly monotonically increasing; bumped on every mutation that
    /// changes `view`. Starts at 0 so the first `wait_after(0)` returns as
    /// soon as anything is published.
    version: u64,
    view: AgentStateView,
    /// Set on Agent::Drop and Agent::wake_state_waiters. Once true, all
    /// future and currently-blocked `wait_after` calls return 0 → the
    /// observer side treats it as a signal to exit.
    closed: bool,
}

impl StateHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HubState {
                version: 0,
                view: AgentStateView::default(),
                closed: false,
            }),
            cv: Condvar::new(),
        })
    }

    /// Apply a mutation in place. Bumps the version + notifies waiters only
    /// if the resulting view differs from the prior one. Logs a single line
    /// on `AgentStateKind` transitions to match the legacy behaviour.
    fn update(&self, f: impl FnOnce(&mut AgentStateView)) {
        let mut g = self.inner.lock().unwrap();
        let prev = g.view.clone();
        f(&mut g.view);
        if g.view != prev {
            g.version = g.version.saturating_add(1);
            if g.view.kind != prev.kind {
                info!(
                    from = ?prev.kind,
                    to = ?g.view.kind,
                    device_serial = %g.view.device_serial,
                    "agent state changed"
                );
            }
            self.cv.notify_all();
        }
    }

    /// Cheap snapshot of the current view.
    fn view(&self) -> AgentStateView {
        self.inner.lock().unwrap().view.clone()
    }

    /// Current monotonic version; bumped by each successful `update`.
    fn version(&self) -> u64 {
        self.inner.lock().unwrap().version
    }

    /// Block until `version > last` OR the hub is closed. Returns the new
    /// version on success, or `0` once closed (a sentinel — the version
    /// counter starts at `0` only before the first update, and no first
    /// caller passes `0` and expects `0` back as "success").
    fn wait_after(&self, last: u64) -> u64 {
        let g = self.inner.lock().unwrap();
        let g = self
            .cv
            .wait_while(g, |s| !s.closed && s.version <= last)
            .unwrap();
        if g.closed {
            0
        } else {
            g.version
        }
    }

    /// Wake all current waiters with the close sentinel. After this no
    /// further `wait_after` call will block — they all see `closed = true`
    /// and return `0`. Idempotent.
    fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        if !g.closed {
            g.closed = true;
            self.cv.notify_all();
        }
    }
}

/// Messages the public [`Agent`] sends to the supervisor task running on the
/// tokio runtime.
#[derive(Debug)]
enum AgentCommand {
    SubmitToken {
        token: [u8; TOKEN_LEN],
        respond: oneshot::Sender<Result<(), AgentError>>,
    },
    ForgetToken {
        respond: oneshot::Sender<Result<(), AgentError>>,
    },
    /// The platform answered a `pending_destination` prompt.
    SetFileDestination {
        drag_id: u32,
        dir: PathBuf,
        respond: oneshot::Sender<Result<(), AgentError>>,
    },
    /// The platform declined a drop.
    RejectDrag {
        drag_id: u32,
    },
    /// Abort one in-flight transfer (a user-visible cancel).
    CancelStream {
        stream_id: u32,
    },
    /// A platform drag proxy is presenting this drag as a native OS drag.
    BeginDragProxy {
        drag_id: u32,
        respond: oneshot::Sender<Result<(), AgentError>>,
    },
    /// Fetch one file of a proxied drag to an exact path. Answers only when the
    /// transfer finishes, so the caller can hold a drag promise open on it.
    FulfillDragFile {
        drag_id: u32,
        index: u32,
        dest: PathBuf,
        respond: oneshot::Sender<Result<(), AgentError>>,
    },
    /// The proxy's OS drag session ended; no more files will be asked for.
    EndDragProxy {
        drag_id: u32,
    },
    Shutdown,
}

struct AgentInner {
    /// Single source of truth for the UI-facing state. Push-based: every
    /// supervisor mutation bumps a version; consumers can `wait_for_state`
    /// instead of polling.
    hub: Arc<StateHub>,
    /// Live transfer progress. Separate from the hub on purpose — see
    /// [`crate::progress`].
    transfers: Arc<Transfers>,
    cmd_tx: mpsc::UnboundedSender<AgentCommand>,
    shutdown_flag: Arc<AtomicBool>,
    _runtime: Runtime,
}

/// Handle to the running agent.
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    /// Start a new agent on a fresh tokio runtime + the OS keyring.
    ///
    /// Without a caller-supplied [`Candidate`] receiver the supervisor
    /// will sit in `Absent` until candidates arrive through some other
    /// path — see [`Agent::start_with`]. Per-platform discovery backends
    /// (Swift `NWBrowser` on macOS, Rust `mdns-sd` on Linux, WinRT on
    /// Windows) push candidates into the agent via their own routes.
    pub fn start() -> Self {
        Self::start_with(Box::new(KeyringStore::with_service(DEFAULT_SERVICE)), None)
    }

    /// Like [`Agent::start`] but with caller-provided token store and
    /// optional pre-built candidate receiver. Tests and the `smoke`
    /// example's `--target` flag pass `Some(rx)` with one or more
    /// pre-loaded [`Candidate`]s; `None` means "no discovery wired up
    /// at construction time" — the supervisor will sit waiting until
    /// candidates arrive (e.g. from the macOS Swift NWBrowser via the
    /// FFI's `add_candidate` route).
    pub fn start_with(
        token_store: Box<dyn TokenStore + Send + Sync>,
        beacon_rx: Option<mpsc::Receiver<Candidate>>,
    ) -> Self {
        init_default_tracing();

        let token_store: Arc<dyn TokenStore + Send + Sync> = Arc::from(token_store);
        let hub = StateHub::new();
        let transfers = Arc::new(Transfers::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<AgentCommand>();
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("tinypipe-agent")
            .build()
            .expect("build tokio runtime");

        let hub_for_supervisor = Arc::clone(&hub);
        let transfers_for_supervisor = Arc::clone(&transfers);
        let token_for_supervisor = Arc::clone(&token_store);
        let shutdown_for_supervisor = Arc::clone(&shutdown_flag);
        runtime.spawn(async move {
            // When the caller didn't supply a candidate channel we
            // fabricate a never-yielding one. The supervisor will sit
            // in Absent until something else (FFI `add_candidate` on
            // macOS, an upcoming Rust mDNS backend on Linux/Windows)
            // wires a real source.
            let beacon_rx = beacon_rx.unwrap_or_else(|| {
                let (_tx, rx) = mpsc::channel::<Candidate>(1);
                rx
            });
            supervisor_loop(
                hub_for_supervisor,
                transfers_for_supervisor,
                token_for_supervisor,
                beacon_rx,
                cmd_rx,
                shutdown_for_supervisor,
            )
            .await;
        });

        let inner = Arc::new(AgentInner {
            hub,
            transfers,
            cmd_tx,
            shutdown_flag,
            _runtime: runtime,
        });

        info!("agent started");
        Agent { inner }
    }

    /// Read the current state — cheap, lock-and-copy.
    pub fn state(&self) -> AgentStateView {
        self.inner.hub.view()
    }

    /// Snapshot every transfer currently in flight, ordered by id.
    ///
    /// Poll this on the UI's own cadence — it is deliberately not part of
    /// [`Agent::state`], because progress changes once per frame and would
    /// otherwise wake every [`Agent::wait_for_state`] observer thousands of
    /// times per file. An empty result means nothing is moving.
    pub fn transfers(&self) -> Vec<StreamProgress> {
        self.inner.transfers.snapshot()
    }

    /// Current state version. Bumped by every state change. Pass it back to
    /// [`Agent::wait_for_state`] to block until the *next* mutation.
    pub fn state_version(&self) -> u64 {
        self.inner.hub.version()
    }

    /// Block the calling thread until the state's version exceeds
    /// `last_version`, then return the new version. Returns `0` if the hub
    /// was closed (via [`Agent::wake_state_waiters`] or [`Agent::Drop`]) —
    /// callers use that as a signal to stop observing.
    ///
    /// Always call [`Agent::state`] *after* this returns to read the new
    /// view; the version is just a sequence number.
    pub fn wait_for_state(&self, last_version: u64) -> u64 {
        self.inner.hub.wait_after(last_version)
    }

    /// Unblock every thread currently parked in [`Agent::wait_for_state`].
    /// All such calls return `0`, the standard "stop observing" sentinel.
    /// Idempotent.
    pub fn wake_state_waiters(&self) {
        self.inner.hub.close();
    }

    /// Answer a [`AgentStateView::pending_destination`] prompt: land the
    /// dropped drag's files in `dir`.
    ///
    /// The platform layer owns the policy — prompt every time, or reuse a
    /// remembered folder and answer immediately. `dir` must already exist.
    pub fn set_file_destination(&self, drag_id: u32, dir: PathBuf) -> Result<(), AgentError> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(AgentCommand::SetFileDestination {
                drag_id,
                dir,
                respond: tx,
            })
            .map_err(|_| AgentError::SupervisorGone)?;
        rx.blocking_recv().map_err(|_| AgentError::SupervisorGone)?
    }

    /// Tell the agent that a platform drag proxy is presenting `drag_id` as a
    /// native OS drag, so its files land where the operator drops them instead
    /// of in a folder chosen up front.
    pub fn begin_drag_proxy(&self, drag_id: u32) -> Result<(), AgentError> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(AgentCommand::BeginDragProxy {
                drag_id,
                respond: tx,
            })
            .map_err(|_| AgentError::SupervisorGone)?;
        rx.blocking_recv().map_err(|_| AgentError::SupervisorGone)?
    }

    /// Fetch one file of a proxied drag to `dest`, returning only once it has
    /// landed (or failed).
    ///
    /// **Blocks the calling thread for the whole transfer**, which is the point:
    /// a drag promise is fulfilled by writing the file and only then reporting
    /// completion, so callers hand this straight to the OS's promise callback
    /// from a background queue. `index` comes from
    /// [`AgentStateView::active_drags`].
    pub fn fulfill_drag_file(
        &self,
        drag_id: u32,
        index: u32,
        dest: PathBuf,
    ) -> Result<(), AgentError> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(AgentCommand::FulfillDragFile {
                drag_id,
                index,
                dest,
                respond: tx,
            })
            .map_err(|_| AgentError::SupervisorGone)?;
        rx.blocking_recv().map_err(|_| AgentError::SupervisorGone)?
    }

    /// The proxy's OS drag session ended; drop the drag and abort anything still
    /// in flight for it.
    pub fn end_drag_proxy(&self, drag_id: u32) -> Result<(), AgentError> {
        self.inner
            .cmd_tx
            .send(AgentCommand::EndDragProxy { drag_id })
            .map_err(|_| AgentError::SupervisorGone)
    }

    /// Decline a dropped drag: nothing is transferred and the drop is forgotten.
    pub fn reject_drag(&self, drag_id: u32) -> Result<(), AgentError> {
        self.inner
            .cmd_tx
            .send(AgentCommand::RejectDrag { drag_id })
            .map_err(|_| AgentError::SupervisorGone)
    }

    /// Abort one in-flight inbound transfer. Any partial file is removed.
    pub fn cancel_stream(&self, stream_id: u32) -> Result<(), AgentError> {
        self.inner
            .cmd_tx
            .send(AgentCommand::CancelStream { stream_id })
            .map_err(|_| AgentError::SupervisorGone)
    }

    /// Persist a base32 pairing token. If a device has been discovered, the
    /// token is keyed by its `device_id`; otherwise it lands under the
    /// `pending` placeholder and gets promoted to the real device_id on
    /// the next successful discovery cycle.
    pub fn submit_token(&self, base32: &str) -> Result<(), AgentError> {
        let token: [u8; TOKEN_LEN] = decode_token(base32)?;
        let (respond_tx, respond_rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(AgentCommand::SubmitToken {
                token,
                respond: respond_tx,
            })
            .map_err(|_| AgentError::SupervisorGone)?;
        // Block synchronously: this is a UI-driven command and the caller is
        // already on a non-tokio thread. The supervisor responds quickly.
        respond_rx
            .blocking_recv()
            .map_err(|_| AgentError::SupervisorGone)?
    }

    /// Clear the cached token. Forgets both the device-keyed entry (if any)
    /// and the `pending` placeholder.
    pub fn forget_token(&self) -> Result<(), AgentError> {
        let (respond_tx, respond_rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(AgentCommand::ForgetToken {
                respond: respond_tx,
            })
            .map_err(|_| AgentError::SupervisorGone)?;
        respond_rx
            .blocking_recv()
            .map_err(|_| AgentError::SupervisorGone)?
    }

    /// Toggle the platform autostart entry. The current value is recoverable
    /// at any time via [`Agent::is_autostart_enabled`] — the OS keeps the
    /// real state (Launch Agent plist on macOS, Run-key entry on Windows,
    /// `.desktop` file on Linux), so we don't shadow it in a config file.
    pub fn set_autostart(&self, enabled: bool) -> Result<(), AgentError> {
        if enabled {
            autostart::enable()?;
        } else {
            autostart::disable()?;
        }
        Ok(())
    }

    pub fn is_autostart_enabled(&self) -> Result<bool, AgentError> {
        Ok(autostart::is_enabled()?)
    }

    /// Signal shutdown and detach. Idempotent. The tokio runtime drains on
    /// `Drop` of `AgentInner` (which we hold the last Arc of after this).
    pub fn shutdown(self) {
        self.inner.shutdown_flag.store(true, Ordering::SeqCst);
        let _ = self.inner.cmd_tx.send(AgentCommand::Shutdown);
        self.inner.hub.close();
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.inner.shutdown_flag.store(true, Ordering::SeqCst);
        let _ = self.inner.cmd_tx.send(AgentCommand::Shutdown);
        // Wake any parked observers so they can release their Agent
        // references and let the runtime drain.
        self.inner.hub.close();
    }
}

/// Idempotent: best-effort install a `tracing-subscriber` writing to stderr
/// at `info` by default, overridable via `RUST_LOG`.
fn init_default_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

// ─── Supervisor ─────────────────────────────────────────────────────────────

/// Top-level supervisor task: drives the Disconnected → Connecting →
/// Authenticated state machine, restarting from the top on any non-fatal
/// failure. Candidate sourcing is push-based: a cached candidate from a
/// prior pairing is tried first (one shot), and after that the supervisor
/// blocks on the beacon channel for fresh device announcements.
async fn supervisor_loop(
    hub: Arc<StateHub>,
    transfers: Arc<Transfers>,
    token_store: Arc<dyn TokenStore + Send + Sync>,
    mut beacon_rx: mpsc::Receiver<Candidate>,
    mut cmd_rx: mpsc::UnboundedReceiver<AgentCommand>,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return;
        }

        // Drain any commands enqueued before the supervisor got to them
        // (e.g. `--token` was submitted while we were sleeping). The
        // session-task loop also drains commands; we just need to keep them
        // moving when no session is active.
        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_command_idle(cmd, &token_store, &hub);
        }

        // 1. Wait for a beacon. The device beacons every 5 s, so a
        //    freshly-plugged device lands here within one beacon period.
        hub.update(|s| {
            if s.kind != AgentStateKind::Pairing {
                s.kind = AgentStateKind::Absent;
            }
        });
        let candidate = match next_beacon(&mut beacon_rx, &mut cmd_rx, &token_store, &hub).await {
            Some(c) => c,
            None => return,
        };

        // 2. Promote pending-placeholder token if any, then look up the
        //    token for this device_id. Keep the candidate in scope across
        //    pairing retries — under mDNS the browser fires `Added` once
        //    per service (correctly so), so we must NOT bounce back to
        //    `next_beacon` after a pairing wait: no new Candidate would
        //    arrive and we'd stall in Pairing indefinitely.
        let token = 'tok: loop {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            promote_pending_token(token_store.as_ref(), &candidate.device_id);
            match token_store.load(&candidate.device_id) {
                Ok(t) => break 'tok t,
                Err(TokenStoreError::NotFound(_)) => {
                    hub.update(|s| {
                        s.kind = AgentStateKind::Pairing;
                        s.device_serial = candidate.device_id.clone();
                        s.last_message = None;
                    });
                    // Block on the command channel. Returns either when a
                    // SubmitToken has populated the keychain (next loop
                    // iteration's load() succeeds) or after a short
                    // timeout — in which case we just loop and wait some
                    // more in Pairing. No re-discovery needed.
                    wait_for_token_or_timeout(&mut cmd_rx, &token_store, &hub, &candidate).await;
                    continue 'tok;
                }
                Err(e) => {
                    warn!(error = %e, "keychain load failed; backing off");
                    hub.update(|s| {
                        s.kind = AgentStateKind::Transient;
                        s.last_message = Some(format!("keychain: {e}"));
                    });
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue 'tok;
                }
            }
        };

        // 3. Connect.
        hub.update(|s| {
            s.kind = AgentStateKind::Connecting;
            s.device_serial = candidate.device_id.clone();
            s.last_message = None;
        });
        let conn = match transport::open(&candidate, &token).await {
            Ok(c) => c,
            Err(TransportError::Unauthorized) => {
                warn!(device_id = %candidate.device_id, "token rejected; clearing and surfacing Pairing");
                let _ = token_store.forget(&candidate.device_id);
                hub.update(|s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message = Some(
                        "The KVM device rejected the pairing token. Re-pair via the web UI.".into(),
                    );
                });
                continue;
            }
            Err(TransportError::Forbidden) => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message = Some(
                        "clipboard_sync is disabled on the KVM device (toggle in web UI).".into(),
                    );
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => {
                warn!(error = %e, "transport::open failed; retry shortly");
                hub.update(|s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some(format!("{e}"));
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        hub.update(|s| {
            s.kind = AgentStateKind::Authenticated;
            s.device_serial = candidate.device_id.clone();
            s.last_message = None;
        });

        // 4. Hand off to the session task. It returns when the connection
        //    closes; we loop back to discover/connect.
        match run_session(conn, &mut cmd_rx, &token_store, &hub, &transfers).await {
            SessionExit::Shutdown => return,
            SessionExit::Reconnect => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some("reconnecting…".into());
                });
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            SessionExit::TokenInvalid => {
                let _ = token_store.forget(&candidate.device_id);
                hub.update(|s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message =
                        Some("The KVM device rotated the token; please re-pair.".into());
                });
            }
            SessionExit::ClipboardSyncDisabled => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message = Some("clipboard_sync was disabled on the KVM device.".into());
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Block until either:
/// - a device beacon arrives → return the candidate;
/// - a [`AgentCommand`] arrives → handle it idle-style and keep waiting;
/// - the beacon channel closes → return `None` to signal supervisor shutdown.
async fn next_beacon(
    beacon_rx: &mut mpsc::Receiver<Candidate>,
    cmd_rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    hub: &Arc<StateHub>,
) -> Option<Candidate> {
    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                let cmd = cmd?;
                if matches!(cmd, AgentCommand::Shutdown) {
                    return None;
                }
                handle_command_idle(cmd, token_store, hub);
            }
            c = beacon_rx.recv() => {
                return c;
            }
        }
    }
}

async fn wait_for_token_or_timeout(
    cmd_rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    hub: &Arc<StateHub>,
    candidate: &Candidate,
) {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return,
            Some(cmd) = cmd_rx.recv() => {
                handle_command_idle(cmd, token_store, hub);
                // After SubmitToken the keystore now has it under either
                // the device_id or the pending placeholder. Loop back to
                // discovery, which promotes pending→device_id.
                if token_store.load(&candidate.device_id).is_ok() {
                    return;
                }
            }
        }
    }
}

fn handle_command_idle(
    cmd: AgentCommand,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    hub: &Arc<StateHub>,
) {
    match cmd {
        AgentCommand::SubmitToken { token, respond } => {
            let serial = hub.view().device_serial;
            let key = if serial.is_empty() {
                PENDING_SERIAL_PLACEHOLDER
            } else {
                serial.as_str()
            };
            let res = token_store.store(key, &token).map_err(AgentError::Keychain);
            if res.is_ok() {
                info!(under = %key, "token persisted to keychain");
            }
            let _ = respond.send(res);
        }
        AgentCommand::ForgetToken { respond } => {
            let serial = hub.view().device_serial;
            let mut last_err: Option<TokenStoreError> = None;
            if !serial.is_empty() {
                if let Err(e) = token_store.forget(&serial) {
                    last_err = Some(e);
                }
            }
            if let Err(e) = token_store.forget(PENDING_SERIAL_PLACEHOLDER) {
                last_err = last_err.or(Some(e));
            }
            let res = match last_err {
                Some(e) => Err(AgentError::Keychain(e)),
                None => Ok(()),
            };
            let _ = respond.send(res);
        }
        // Drag commands only mean anything inside a session, which owns the
        // drag driver and the streaming engine. Reaching here means the session
        // ended between the prompt and the answer.
        AgentCommand::SetFileDestination { respond, .. } => {
            let _ = respond.send(Err(AgentError::NoSession));
        }
        AgentCommand::BeginDragProxy { respond, .. }
        | AgentCommand::FulfillDragFile { respond, .. } => {
            let _ = respond.send(Err(AgentError::NoSession));
        }
        AgentCommand::RejectDrag { .. }
        | AgentCommand::CancelStream { .. }
        | AgentCommand::EndDragProxy { .. } => {}
        AgentCommand::Shutdown => {}
    }
}

/// If the user typed a token before any device was discovered, it lives
/// under [`PENDING_SERIAL_PLACEHOLDER`]. Once discovery surfaces a real
/// `device_id`, copy the token under it and forget the placeholder.
fn promote_pending_token(token_store: &dyn TokenStore, device_id: &str) {
    let Ok(token) = token_store.load(PENDING_SERIAL_PLACEHOLDER) else {
        return;
    };
    if token_store.load(device_id).is_ok() {
        // Already have a device-keyed token; drop the placeholder.
        let _ = token_store.forget(PENDING_SERIAL_PLACEHOLDER);
        return;
    }
    if token_store.store(device_id, &token).is_ok() {
        let _ = token_store.forget(PENDING_SERIAL_PLACEHOLDER);
        info!(device_id, "promoted pending token to device-keyed entry");
    }
}

#[derive(Debug)]
enum SessionExit {
    Shutdown,
    Reconnect,
    TokenInvalid,
    ClipboardSyncDisabled,
}

/// Bounded queue feeding the writer task. Outbound stream frames (~63 KiB
/// each) and small control frames share it; when it fills, the per-stream
/// sender tasks block on `send().await` — that's the streaming backpressure
/// that keeps a multi-gigabyte transfer in constant memory.
const OUT_QUEUE: usize = 16;
/// Completed inbound transfers waiting to be applied to the OS clipboard.
const COMPLETED_QUEUE: usize = 4;

/// Runs an authenticated session until the WS closes or shutdown is signaled.
///
/// The connection is **split**: a dedicated [`writer_task`] owns the WS sink
/// (and the keepalive ping), while this loop owns the read half plus the
/// shared [`StreamEngine`]. Every transfer runs as its own task, so a
/// backpressured outbound stream stalls only on the bounded `out_tx` channel —
/// never on the reader. The loop demuxes inbound frames, drives the clipboard
/// planner, and applies completed inbound streams to the OS clipboard.
async fn run_session(
    conn: Connection,
    cmd_rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    hub: &Arc<StateHub>,
    transfers: &Arc<Transfers>,
) -> SessionExit {
    // Build the OS clipboard bridge for this session.
    let bridge = match ClipboardBridge::new() {
        Ok(b) => Arc::new(b),
        Err(e) => {
            warn!(error = %e, "ClipboardBridge::new failed; running without clipboard sync");
            // Still drain the WS so we can detect close + reconnect.
            return drain_until_close(conn).await;
        }
    };

    // Driver starts without peer capabilities. The Hello dance is
    // client-initiated: when a client connects on the other side of the
    // relay it ships its Hello over the WS; `handle_inbound` resets state,
    // adopts the peer's caps, and replies with our Hello.
    // A fresh Hello later means the client reconnected — we reset again.
    let driver_bridge: Arc<dyn crate::clipboard::ClipboardSink> = bridge.clone();
    let mut driver = ClipDriver::new(driver_bridge);
    // Drag shares the streaming engine and the file machinery with the
    // clipboard; only the offer bookkeeping differs.
    let mut drag = DragDriver::new();
    let (tick_tx, mut tick_rx) = mpsc::unbounded_channel::<()>();
    let watcher = match bridge.spawn_watcher(tick_tx) {
        Ok(h) => Some(h),
        Err(e) => {
            warn!(error = %e, "clipboard watcher failed to start; outbound sync disabled");
            None
        }
    };

    // Split the WS and stand up the streaming plumbing. `out_tx` is the writer
    // task's inbox; the engine + this loop + each per-stream task hold clones.
    let (sink, mut reader) = conn.split();
    let (out_tx, out_rx) = mpsc::channel::<Envelope>(OUT_QUEUE);
    let (completed_tx, mut completed_rx) = mpsc::channel::<Completed>(COMPLETED_QUEUE);
    let mut engine = StreamEngine::new(out_tx.clone(), completed_tx, transfers.clone());
    let mut writer_handle = tokio::spawn(writer_task(sink, out_rx));
    // Promise fulfilment is request/response over an inherently streaming layer:
    // `fulfill_drag_file` blocks its caller until the file lands, so park the
    // responder here against the stream that will answer it.
    let mut fulfillments: HashMap<u32, oneshot::Sender<Result<(), AgentError>>> = HashMap::new();
    let mut writer_dead = false;

    // Liveness: the writer task pings every PING_INTERVAL; here we just break
    // the session if no inbound frame (binary, ping, pong, …) arrived within
    // IDLE_TIMEOUT. The relay's own pings count as liveness, so we only
    // reconnect when both directions go quiet.
    const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
    const IDLE_CHECK: Duration = Duration::from_secs(20);
    let mut idle_check = tokio::time::interval(IDLE_CHECK);
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle_check.tick().await; // consume the immediate first tick

    let exit = 'session: loop {
        tokio::select! {
            biased;

            // 0. Writer task exited (a send failed / timed out / the WS broke).
            _ = &mut writer_handle => {
                writer_dead = true;
                warn!("writer task exited; reconnecting");
                break 'session SessionExit::Reconnect;
            }

            // 1. Supervisor command — above the reader so a Shutdown is never
            //    starved by a sustained inbound flood.
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    AgentCommand::Shutdown => break 'session SessionExit::Shutdown,
                    AgentCommand::SetFileDestination { drag_id, dir, respond } => {
                        let result = match drag.set_destination(drag_id, dir) {
                            Ok(reqs) => {
                                match start_pulls(reqs, &mut engine, &mut drag, &out_tx).await {
                                    Ok(()) => Ok(()),
                                    Err(()) => break 'session SessionExit::Reconnect,
                                }
                            }
                            Err(e) => Err(AgentError::Drag(e)),
                        };
                        let _ = respond.send(result);
                        publish_drag_state(hub, &drag);
                    }
                    AgentCommand::RejectDrag { drag_id } => {
                        for stream_id in drag.reject(drag_id) {
                            engine.cancel_inbound(stream_id, &out_tx).await;
                        }
                        publish_drag_state(hub, &drag);
                    }
                    AgentCommand::CancelStream { stream_id } => {
                        engine.cancel_inbound(stream_id, &out_tx).await;
                    }
                    AgentCommand::BeginDragProxy { drag_id, respond } => {
                        let result = drag.begin_proxy(drag_id).map_err(AgentError::Drag);
                        let _ = respond.send(result);
                        publish_drag_state(hub, &drag);
                    }
                    AgentCommand::FulfillDragFile { drag_id, index, dest, respond } => {
                        match drag.pull_file(drag_id, index, dest) {
                            Ok(req) => {
                                let stream_id = engine.open_inbound(
                                    req.compression, req.size, req.meta.clone(), req.sink());
                                let open = drag.stream_open_for(&req, stream_id);
                                // Register before sending, so a stream that
                                // completes immediately still finds its waiter.
                                fulfillments.insert(stream_id, respond);
                                if out_tx.send(open).await.is_err() {
                                    break 'session SessionExit::Reconnect;
                                }
                            }
                            Err(e) => {
                                let _ = respond.send(Err(AgentError::Drag(e)));
                            }
                        }
                    }
                    AgentCommand::EndDragProxy { drag_id } => {
                        for stream_id in drag.end_proxy(drag_id) {
                            engine.cancel_inbound(stream_id, &out_tx).await;
                        }
                        publish_drag_state(hub, &drag);
                    }
                    other => handle_command_idle(other, token_store, hub),
                }
            }

            // 2. Inbound WS frame.
            frame = reader.next_envelope() => {
                match frame {
                    Ok(None) => break 'session SessionExit::Reconnect,
                    Ok(Some(env)) => {
                        // A fresh Hello resets all per-connection state; discard
                        // any completion queued from the previous generation so
                        // it can't clobber the OS clipboard after the reset.
                        let was_hello = matches!(env.message, Some(envelope::Message::Hello(_)));
                        if handle_inbound(env, &mut engine, &mut driver, &mut drag, hub, &out_tx)
                            .await
                            .is_err()
                        {
                            warn!("writer gone while handling inbound; reconnecting");
                            break 'session SessionExit::Reconnect;
                        }
                        if was_hello {
                            while completed_rx.try_recv().is_ok() {}
                        }
                    }
                    Err(TransportError::Closed(Some(4001), _)) => break 'session SessionExit::TokenInvalid,
                    Err(TransportError::Closed(Some(4002), _)) => break 'session SessionExit::ClipboardSyncDisabled,
                    Err(e) => {
                        warn!(error = %e, "WebSocket read error; reconnecting");
                        break 'session SessionExit::Reconnect;
                    }
                }
            }

            // 3. A pulled inbound stream reported its outcome → hand it to the
            //    planner. On success the planner applies the whole clipboard
            //    item once every flavor is in; on failure it drops that one
            //    flavor so the rest of the item can still apply.
            Some(done) = completed_rx.recv() => {
                // Both features pull over the same engine, so a result is
                // offered to each; only the one that opened it has a slot for
                // that stream_id and the other ignores it.
                match (done.success, done.bytes, done.path) {
                    // A content form: bytes in hand. Clipboard-only — a drag
                    // pulls files, never content forms.
                    (true, Some(bytes), _) => driver.on_stream_complete(done.stream_id, bytes),
                    // A file: already committed to disk by the streaming layer.
                    (true, None, Some(path)) => {
                        driver.on_stream_file_complete(done.stream_id, path.clone());
                        drag.on_stream_file_complete(done.stream_id, path);
                    }
                    (true, None, None) => {
                        warn!(stream_id = done.stream_id, "stream reported success with no payload");
                        driver.on_stream_failed(done.stream_id);
                        drag.on_stream_failed(done.stream_id);
                    }
                    (false, ..) => {
                        driver.on_stream_failed(done.stream_id);
                        drag.on_stream_failed(done.stream_id);
                    }
                }
                // Release a drag promise waiting on this stream, if any.
                if let Some(respond) = fulfillments.remove(&done.stream_id) {
                    let _ = respond.send(if done.success {
                        Ok(())
                    } else {
                        Err(AgentError::TransferFailed)
                    });
                }
                publish_drag_state(hub, &drag);
            }

            // 4. Local clipboard change → ClipboardOffer.
            Some(()) = tick_rx.recv() => {
                match bridge.read_snapshot() {
                    Ok(flavors) => {
                        // Drop anything that's an echo of the inbound apply.
                        let flavors = driver.filter_suppressed(flavors);
                        if let Some(env) = driver.build_offer(flavors).await {
                            if out_tx.send(env).await.is_err() {
                                break 'session SessionExit::Reconnect;
                            }
                        }
                    }
                    Err(e) => warn!(error = %e, "reading the clipboard failed"),
                }
            }

            // 5. Idle-timeout check.
            _ = idle_check.tick() => {
                let idle = reader.idle_for();
                if idle > IDLE_TIMEOUT {
                    warn!(
                        idle_secs = idle.as_secs(),
                        idle_timeout_secs = IDLE_TIMEOUT.as_secs(),
                        "no inbound frames within idle timeout; reconnecting"
                    );
                    break 'session SessionExit::Reconnect;
                }
            }
        }
    };

    if let Some(w) = watcher {
        w.stop();
    }
    // Tear down in order: abort in-flight stream tasks, then drop every `out_tx`
    // sender (this loop's + the engine's) so the writer observes a closed
    // channel, flushes a graceful Close, and exits. Skip the join if the writer
    // already died (its handle is spent — re-polling it would panic).
    engine.reset();
    drop(engine);
    drop(out_tx);
    if !writer_dead {
        let _ = tokio::time::timeout(Duration::from_secs(1), writer_handle).await;
    }
    exit
}

/// Owns the WS sink for one session: serializes queued [`Envelope`]s and emits
/// a periodic keepalive ping. Exits — closing the WS — when `out_rx` closes
/// (session teardown) or a send fails (broken link; the main loop notices the
/// finished handle and reconnects).
async fn writer_task(mut sink: ConnSink, mut out_rx: mpsc::Receiver<Envelope>) {
    const PING_INTERVAL: Duration = Duration::from_secs(20);
    // A single frame/ping that can't flush within this long means the link is
    // wedged (peer/relay stopped reading). Exit so `out_rx` closes — which wakes
    // any `out_tx.send` parked in the demux loop with an error and lets the
    // session reconnect, instead of hanging until the OS TCP teardown.
    const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // consume the immediate first tick

    loop {
        tokio::select! {
            biased;
            maybe = out_rx.recv() => match maybe {
                Some(env) => match tokio::time::timeout(WRITE_TIMEOUT, sink.send_envelope(&env)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        warn!(error = %e, "writer send failed; closing session");
                        return;
                    }
                    Err(_) => {
                        warn!(timeout_secs = WRITE_TIMEOUT.as_secs(), "writer send timed out; closing session");
                        return;
                    }
                },
                None => break, // all senders dropped → session over
            },
            _ = ping.tick() => match tokio::time::timeout(WRITE_TIMEOUT, sink.send_ping()).await {
                Ok(Ok(())) => trace!("sent keepalive ping"),
                Ok(Err(e)) => {
                    warn!(error = %e, "writer ping failed; closing session");
                    return;
                }
                Err(_) => {
                    warn!(timeout_secs = WRITE_TIMEOUT.as_secs(), "writer ping timed out; closing session");
                    return;
                }
            },
        }
    }
    let _ = sink.close().await;
}

/// Demux one inbound envelope: mutate the planner/engine and enqueue any
/// responses on `out_tx`. A fresh `Hello` resets all per-connection state.
/// Returns `Err(())` if the writer channel is gone (→ the session reconnects).
async fn handle_inbound(
    env: Envelope,
    engine: &mut StreamEngine,
    driver: &mut ClipDriver,
    drag: &mut DragDriver,
    hub: &Arc<StateHub>,
    out_tx: &mpsc::Sender<Envelope>,
) -> Result<(), ()> {
    let Some(msg) = env.message else {
        warn!("inbound envelope without a message; ignoring");
        return Ok(());
    };
    match msg {
        envelope::Message::Hello(hello) => {
            engine.reset();
            driver.reset();
            drag.reset();
            let caps = transport::parse_peer_hello(hello);
            let supports_clipboard = caps.supports_feature(Feature::ClipboardV1);
            driver.set_peer(caps.clone());
            drag.set_peer(caps);
            info!(
                supports_clipboard,
                supports_drag = drag.peer_supports_drag(),
                "peer Hello received; per-connection state reset"
            );
            // A fresh peer can't have a drop pending on the old one.
            publish_drag_state(hub, drag);
            out_tx
                .send(transport::build_hello())
                .await
                .map_err(|_| ())?;
        }
        envelope::Message::ClipboardOffer(offer) => {
            // Inlined reps are applied inside handle_offer; the rest come back
            // as pull requests. Open an inbound stream for each and ask the
            // peer to send it.
            for req in driver.handle_offer(offer).await {
                let stream_id =
                    engine.open_inbound(req.compression, req.size, req.meta.clone(), req.sink());
                out_tx
                    .send(driver.stream_open_for(&req, stream_id))
                    .await
                    .map_err(|_| ())?;
            }
        }
        envelope::Message::StreamOpen(open) => {
            // `source` says which feature's offer is being pulled from.
            if matches!(open.source, Some(stream_open::Source::DragItem(_))) {
                let reply = drag.handle_stream_open(open);
                out_tx.send(reply).await.map_err(|_| ())?;
            } else {
                match driver.handle_stream_open(open) {
                    StreamOpenOutcome::Spawn {
                        stream_id,
                        source,
                        compression,
                        label,
                    } => engine.start_outbound(stream_id, source, compression, label),
                    StreamOpenOutcome::Reply(env) => out_tx.send(env).await.map_err(|_| ())?,
                }
            }
        }
        envelope::Message::StreamData(data) => engine.on_data(data.stream_id, data.data).await,
        envelope::Message::StreamClose(close) => {
            let status = stream_close::Status::try_from(close.status)
                .unwrap_or(stream_close::Status::StreamStatusError);
            engine.on_close(close.stream_id, status).await;
        }
        envelope::Message::StreamCancel(cancel) => {
            if let Some(env) = engine.cancel_outbound(cancel.stream_id) {
                out_tx.send(env).await.map_err(|_| ())?;
            }
        }
        envelope::Message::DragOffer(offer) => {
            // Lazy by design: a drag crossing the screen moves no bytes. The
            // pulls start only once DragEnd says it was actually dropped.
            drag.handle_offer(offer);
        }
        envelope::Message::DragEnd(end) => {
            match drag.handle_end(end) {
                DragEndOutcome::Nothing => {}
                // The platform layer decides where the files go; the drop waits
                // in `pending_destination` until it answers.
                DragEndOutcome::NeedDestination(_) => {}
                DragEndOutcome::Cancel(ids) => {
                    for stream_id in ids {
                        engine.cancel_inbound(stream_id, out_tx).await;
                    }
                }
            }
            publish_drag_state(hub, drag);
        }
    }
    Ok(())
}

/// Open an inbound stream per pulled representation and ask the peer to send
/// it. Registering the stream with the driver first means a result that arrives
/// immediately still finds its slot.
async fn start_pulls(
    reqs: Vec<PullReq>,
    engine: &mut StreamEngine,
    drag: &mut DragDriver,
    out_tx: &mpsc::Sender<Envelope>,
) -> Result<(), ()> {
    for req in reqs {
        let stream_id =
            engine.open_inbound(req.compression, req.size, req.meta.clone(), req.sink());
        let open = drag.stream_open_for(&req, stream_id);
        out_tx.send(open).await.map_err(|_| ())?;
    }
    Ok(())
}

/// Mirror the drag driver's UI-facing state into the hub: the drop waiting for a
/// folder, and the drags a platform proxy could present natively.
fn publish_drag_state(hub: &Arc<StateHub>, drag: &DragDriver) {
    let pending = drag.pending_drop();
    let active = drag.active_drags();
    hub.update(|v| {
        v.pending_destination = pending;
        v.active_drags = active;
    });
}

async fn drain_until_close(conn: Connection) -> SessionExit {
    let (_sink, mut reader) = conn.split();
    loop {
        match reader.next_envelope().await {
            Ok(None) | Err(_) => return SessionExit::Reconnect,
            Ok(Some(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_hub_publishes_and_snapshots() {
        let hub = StateHub::new();
        assert_eq!(hub.version(), 0);
        assert_eq!(hub.view().kind, AgentStateKind::Absent);

        hub.update(|s| {
            s.kind = AgentStateKind::Pairing;
            s.device_serial = "dev-123".into();
        });
        assert_eq!(hub.version(), 1);
        assert_eq!(hub.view().kind, AgentStateKind::Pairing);
        assert_eq!(hub.view().device_serial, "dev-123");

        // Identical write should NOT bump the version.
        hub.update(|s| {
            s.kind = AgentStateKind::Pairing;
            s.device_serial = "dev-123".into();
        });
        assert_eq!(hub.version(), 1);
    }

    #[test]
    fn state_hub_wait_after_returns_on_change() {
        let hub = StateHub::new();
        let hub_for_thread = Arc::clone(&hub);
        let handle = std::thread::spawn(move || hub_for_thread.wait_after(0));

        // Give the waiter a moment to park on the condvar.
        std::thread::sleep(Duration::from_millis(50));
        hub.update(|s| s.kind = AgentStateKind::Connecting);

        let new_version = handle.join().unwrap();
        assert_eq!(new_version, 1);
    }

    #[test]
    fn state_hub_close_unblocks_all_waiters_with_zero() {
        let hub = StateHub::new();
        let hub_for_thread = Arc::clone(&hub);
        let handle = std::thread::spawn(move || hub_for_thread.wait_after(0));

        std::thread::sleep(Duration::from_millis(50));
        hub.close();

        let version = handle.join().unwrap();
        assert_eq!(version, 0);
    }

    #[test]
    fn state_hub_close_is_idempotent() {
        let hub = StateHub::new();
        hub.close();
        hub.close();
        // Closed hub returns 0 immediately for any wait_after call.
        assert_eq!(hub.wait_after(0), 0);
    }
}
