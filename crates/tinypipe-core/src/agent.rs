//! High-level [`Agent`] wrapping the lifecycle of a single connected JetKVM.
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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, trace, warn};

use tinypipe_protocol::{decode_token, TokenError, TOKEN_LEN};

use crate::autostart;
use crate::clip_v1::ClipDriver;
use crate::clipboard::ClipboardBridge;
use crate::config::{Config, ConfigError, DeviceCache};
use crate::discovery::{self, Candidate};
use crate::secrets::{
    KeyringStore, TokenStore, TokenStoreError, DEFAULT_SERVICE, PENDING_SERIAL_PLACEHOLDER,
};
use crate::transport::{self, Connection, TransportError};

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
    #[error("agent supervisor channel closed")]
    SupervisorGone,
}

/// UI-facing connection state. Same variants the platform UIs already render.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentStateKind {
    /// No JetKVM detected on USB.
    Absent,
    /// JetKVM detected but no pairing token stored.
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
    Shutdown,
}

struct AgentInner {
    /// Single source of truth for the UI-facing state. Push-based: every
    /// supervisor mutation bumps a version; consumers can `wait_for_state`
    /// instead of polling.
    hub: Arc<StateHub>,
    cmd_tx: mpsc::UnboundedSender<AgentCommand>,
    shutdown_flag: Arc<AtomicBool>,
    _runtime: Runtime,
}

/// Handle to the running agent.
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    /// Start a new agent on a fresh tokio runtime + the OS keyring, using
    /// the real IPv6 beacon listener for discovery.
    pub fn start() -> Self {
        Self::start_with(Box::new(KeyringStore::with_service(DEFAULT_SERVICE)), None)
    }

    /// Like [`Agent::start`] but with caller-provided token store and
    /// optional pre-built candidate receiver. Tests and the `smoke`
    /// example's `--target` flag pass `Some(rx)` with one or more
    /// pre-loaded [`Candidate`]s to skip the real UDP beacon listener;
    /// `None` triggers the production
    /// [`discovery::start_beacon_listener`] path.
    pub fn start_with(
        token_store: Box<dyn TokenStore + Send + Sync>,
        beacon_rx: Option<mpsc::Receiver<Candidate>>,
    ) -> Self {
        init_default_tracing();

        let token_store: Arc<dyn TokenStore + Send + Sync> = Arc::from(token_store);
        let hub = StateHub::new();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<AgentCommand>();
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("tinypipe-agent")
            .build()
            .expect("build tokio runtime");

        let hub_for_supervisor = Arc::clone(&hub);
        let token_for_supervisor = Arc::clone(&token_store);
        let shutdown_for_supervisor = Arc::clone(&shutdown_flag);
        runtime.spawn(async move {
            // The beacon listener needs a tokio context (it spawns its own
            // task), so create it inside the runtime if the caller didn't
            // supply one.
            let beacon_rx = beacon_rx.unwrap_or_else(discovery::start_beacon_listener);
            supervisor_loop(
                hub_for_supervisor,
                token_for_supervisor,
                beacon_rx,
                cmd_rx,
                shutdown_for_supervisor,
            )
            .await;
        });

        let inner = Arc::new(AgentInner {
            hub,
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
/// blocks on the beacon channel for fresh JetKVM announcements.
async fn supervisor_loop(
    hub: Arc<StateHub>,
    token_store: Arc<dyn TokenStore + Send + Sync>,
    mut beacon_rx: mpsc::Receiver<Candidate>,
    mut cmd_rx: mpsc::UnboundedReceiver<AgentCommand>,
    shutdown: Arc<AtomicBool>,
) {
    // Try the persisted DeviceCache once at startup — common case is "I
    // restarted the agent with the JetKVM still plugged in", where we
    // shouldn't have to wait for the next beacon (~5 s steady-state) to
    // reconnect. If the cached connect fails for any reason, we fall
    // through to the beacon path for the rest of the agent's life.
    let mut cached_left_to_try = Config::load()
        .ok()
        .and_then(|c| c.device_cache.clone())
        .and_then(cached_to_candidate);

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

        // 1. Obtain a candidate — cached fast path first, then beacons.
        hub.update(|s| {
            if s.kind != AgentStateKind::Pairing {
                s.kind = AgentStateKind::Absent;
            }
        });
        let candidate = if let Some(c) = cached_left_to_try.take() {
            debug!(device_id = %c.device_id, "using cached candidate (one-shot)");
            c
        } else {
            match next_beacon(&mut beacon_rx, &mut cmd_rx, &token_store, &hub).await {
                Some(c) => c,
                None => return,
            }
        };

        // 2. Promote pending-placeholder token if any, then look up the token
        //    for this device_id.
        promote_pending_token(token_store.as_ref(), &candidate.device_id);
        let token = match token_store.load(&candidate.device_id) {
            Ok(t) => t,
            Err(TokenStoreError::NotFound(_)) => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message = None;
                });
                // Wait for the user to submit a token, or a few seconds, then
                // re-enumerate (the JetKVM may have moved).
                wait_for_token_or_timeout(&mut cmd_rx, &token_store, &hub, &candidate).await;
                continue;
            }
            Err(e) => {
                warn!(error = %e, "keychain load failed; backing off");
                hub.update(|s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some(format!("keychain: {e}"));
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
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
                    s.last_message =
                        Some("JetKVM rejected the pairing token. Re-pair via the web UI.".into());
                });
                continue;
            }
            Err(TransportError::Forbidden) => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message =
                        Some("clipboard_sync is disabled on the JetKVM (toggle in web UI).".into());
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

        // 4. Persist the candidate to the cache so the next launch can skip
        //    discovery. Resolve scope_id back to a name here — kernel
        //    indexes aren't stable across reboots, so the persisted form
        //    is the interface name.
        if let Some(iface_name) = discovery::if_indextoname(candidate.scope_id) {
            if let Ok(mut cfg) = Config::load() {
                cfg.device_cache = Some(DeviceCache {
                    device_id: candidate.device_id.clone(),
                    interface: iface_name,
                    link_local: candidate.peer.to_string(),
                    tcp_port: candidate.tcp_port,
                });
                if let Err(e) = cfg.save() {
                    warn!(error = %e, "failed to persist device_cache to config");
                }
            }
        } else {
            trace!(
                scope_id = candidate.scope_id,
                "candidate has no resolvable interface name; skipping cache write"
            );
        }

        hub.update(|s| {
            s.kind = AgentStateKind::Authenticated;
            s.device_serial = candidate.device_id.clone();
            s.last_message = None;
        });

        // 5. Hand off to the session task. It returns when the connection
        //    closes; we loop back to discover/connect.
        match run_session(conn, &mut cmd_rx, &token_store, &hub).await {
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
                    s.last_message = Some("JetKVM rotated the token; please re-pair.".into());
                });
            }
            SessionExit::ClipboardSyncDisabled => {
                hub.update(|s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message = Some("clipboard_sync was disabled on the JetKVM.".into());
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Best-effort conversion from a persisted [`DeviceCache`] back into a
/// [`Candidate`] we can attempt a connect against. Returns `None` if:
/// - the stored `link_local` isn't a parseable IPv6 address; or
/// - the stored `interface` name no longer resolves to a kernel scope id
///   (the NIC has vanished — e.g. JetKVM plugged into a different USB
///   port; we'll just wait for a beacon instead).
fn cached_to_candidate(cache: DeviceCache) -> Option<Candidate> {
    let ll = cache.link_local.parse::<std::net::Ipv6Addr>().ok()?;
    let scope_id = discovery::scope_id_for(&cache.interface)?;
    Some(Candidate {
        scope_id,
        peer: ll,
        device_id: cache.device_id,
        tcp_port: cache.tcp_port,
    })
}

/// Block until either:
/// - a JetKVM beacon arrives → return the candidate;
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

/// Runs an authenticated session until the WS closes or shutdown is signaled.
async fn run_session(
    mut conn: Connection,
    cmd_rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    hub: &Arc<StateHub>,
) -> SessionExit {
    // Build the OS clipboard bridge for this session.
    let bridge = match ClipboardBridge::new() {
        Ok(b) => Arc::new(b),
        Err(e) => {
            warn!(error = %e, "ClipboardBridge::new failed; running without clipboard sync");
            // Still drain the WS so we can detect close + reconnect.
            return drain_until_close(&mut conn).await;
        }
    };

    // Driver starts without peer capabilities — they arrive when the
    // peer's Hello flows in via `next_envelope` (could be immediate if
    // a client is already connected, or never if not).
    let mut driver = ClipDriver::new(Arc::clone(&bridge));
    let (tick_tx, mut tick_rx) = mpsc::unbounded_channel::<()>();
    let watcher = match bridge.spawn_watcher(tick_tx) {
        Ok(h) => Some(h),
        Err(e) => {
            warn!(error = %e, "clipboard watcher failed to start; outbound sync disabled");
            None
        }
    };

    // Liveness: send an outbound ping every PING_INTERVAL and break the
    // session if we haven't received ANY inbound frame (binary, ping,
    // pong, …) in IDLE_TIMEOUT. The relay also pings us every 30 s (per
    // spec); those updates count toward our liveness clock too, so we
    // only reconnect when both directions stop talking.
    const PING_INTERVAL: Duration = Duration::from_secs(20);
    const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // consume the immediate first tick

    let exit = loop {
        tokio::select! {
            // 1. Inbound WS frame.
            frame = conn.next_envelope() => {
                match frame {
                    Ok(None) => break SessionExit::Reconnect,
                    Ok(Some(env)) => {
                        match driver.handle_inbound(env) {
                            Ok(outbox) => {
                                for env in outbox {
                                    if let Err(e) = conn.send_envelope(&env).await {
                                        warn!(error = %e, "send_envelope failed; reconnecting");
                                        break;
                                    }
                                }
                            }
                            Err(e) => warn!(error = %e, "handle_inbound failed"),
                        }
                    }
                    Err(TransportError::Closed(Some(4001), _)) => break SessionExit::TokenInvalid,
                    Err(TransportError::Closed(Some(4002), _)) => break SessionExit::ClipboardSyncDisabled,
                    Err(e) => {
                        warn!(error = %e, "WebSocket read error; reconnecting");
                        break SessionExit::Reconnect;
                    }
                }
            }

            // 2. Local clipboard change.
            Some(()) = tick_rx.recv() => {
                match bridge.read_representations() {
                    Ok(reps) => {
                        // Filter out reps the inbound apply just wrote.
                        let reps: Vec<_> = reps
                            .into_iter()
                            .filter(|r| !driver.should_suppress(r))
                            .collect();
                        match driver.build_local_offer(reps) {
                            Ok(Some((env, id))) => {
                                debug!(offer_id = id, "sending ClipboardOfferV1");
                                if let Err(e) = conn.send_envelope(&env).await {
                                    warn!(error = %e, "send offer failed; reconnecting");
                                    break SessionExit::Reconnect;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => warn!(error = %e, "build_local_offer failed"),
                        }
                    }
                    Err(e) => warn!(error = %e, "read_representations failed"),
                }
            }

            // 3. Supervisor command.
            Some(cmd) = cmd_rx.recv() => {
                match &cmd {
                    AgentCommand::Shutdown => break SessionExit::Shutdown,
                    _ => handle_command_idle(cmd, token_store, hub),
                }
            }

            // 4. Ping + idle check tick.
            _ = ping.tick() => {
                let idle = conn.idle_for();
                if idle > IDLE_TIMEOUT {
                    warn!(
                        idle_secs = idle.as_secs(),
                        idle_timeout_secs = IDLE_TIMEOUT.as_secs(),
                        "no inbound frames within idle timeout; reconnecting"
                    );
                    break SessionExit::Reconnect;
                }
                if let Err(e) = conn.send_ping().await {
                    warn!(error = %e, "ping send failed; reconnecting");
                    break SessionExit::Reconnect;
                }
                trace!(idle_secs = idle.as_secs(), "sent ping");
            }
        }
    };

    if let Some(w) = watcher {
        w.stop();
    }
    let _ = conn.close().await;
    exit
}

async fn drain_until_close(conn: &mut Connection) -> SessionExit {
    loop {
        match conn.next_envelope().await {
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
