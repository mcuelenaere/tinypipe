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
//! - **Discovering**: walk host interfaces, ask the `LinkLocalScanner` for
//!   neighbors, probe each `/info`. If a `device_cache` is set in
//!   [`Config`], try it first to skip enumeration.
//! - **Connecting**: pick a candidate, look up its token in the keychain
//!   (or fall back to the `pending` placeholder for a token the user typed
//!   before the device was discovered). `transport::open` returns a Hello-
//!   exchanged [`Connection`]; the supervisor spawns a session task and
//!   transitions to Authenticated.
//! - **Authenticated**: the session task owns a [`ClipDriver`] and runs
//!   `tokio::select` over (next WS frame, next clipboard tick, supervisor
//!   message). When the WS closes the supervisor unwinds and loops back to
//!   Discovering.
//!
//! ## Public surface
//!
//! The Swift / nwg / GTK4 platform UIs only consume [`Agent::state`] +
//! the imperative methods ([`Agent::submit_token`], [`Agent::forget_token`],
//! [`Agent::set_autostart`]). Their signatures match the Phase-0 stub
//! exactly so the platform binaries don't change.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use tinypipe_protocol::{decode_token, TokenError, TOKEN_LEN};

use crate::autostart;
use crate::clip_v1::{ClipDriver, ClipV1Error};
use crate::clipboard::{ClipboardBridge, ClipboardError};
use crate::config::{Config, ConfigError, DeviceCache};
use crate::discovery::{
    Candidate, Discovery, DiscoveryConfig, JetKvmInfo, LinkLocalScanner, SystemLinkLocalScanner,
    RELAY_PORT,
};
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
    #[error("clipboard: {0}")]
    Clipboard(#[from] ClipboardError),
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
    /// Public-facing view; mirrored from the supervisor-owned Mutex by a
    /// dedicated thread (see [`Agent::start_with`]).
    state: Mutex<AgentStateView>,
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
    pub fn start() -> Self {
        Self::start_with(
            Box::new(KeyringStore::with_service(DEFAULT_SERVICE)),
            Box::new(SystemLinkLocalScanner),
        )
    }

    /// Like [`Agent::start`] but with caller-provided token store + scanner.
    /// Used by tests and the `--target` CLI flag (StaticScanner).
    pub fn start_with(
        token_store: Box<dyn TokenStore + Send + Sync>,
        scanner: Box<dyn LinkLocalScanner>,
    ) -> Self {
        init_default_tracing();

        let token_store: Arc<dyn TokenStore + Send + Sync> = Arc::from(token_store);
        let state = Arc::new(Mutex::new(AgentStateView::default()));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<AgentCommand>();
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("tinypipe-agent")
            .build()
            .expect("build tokio runtime");

        let state_for_supervisor = Arc::clone(&state);
        let token_for_supervisor = Arc::clone(&token_store);
        let shutdown_for_supervisor = Arc::clone(&shutdown_flag);
        runtime.spawn(async move {
            supervisor_loop(
                state_for_supervisor,
                token_for_supervisor,
                scanner,
                cmd_rx,
                shutdown_for_supervisor,
            )
            .await;
        });

        let inner = Arc::new(AgentInner {
            state: Mutex::new(AgentStateView::default()),
            cmd_tx,
            shutdown_flag,
            _runtime: runtime,
        });

        // The supervisor maintains its own Mutex<AgentStateView>, but the
        // public `state()` reads from `inner.state`. Mirror updates by giving
        // them the same Arc-wrapped Mutex via an alias under a single owner.
        // Simplest way: we just hand the same Arc<Mutex<…>> we passed to
        // supervisor_loop *into* the inner state slot. Replace the freshly
        // constructed slot with a clone of the supervisor's.
        {
            let mut g = inner.state.lock().unwrap();
            *g = state.lock().unwrap().clone();
        }
        let inner_alias = inner.clone();
        // Spawn a tiny mirror task that polls the supervisor-owned Mutex and
        // copies it into `inner.state` on change. (Avoids re-architecting the
        // shared-state aliasing; the supervisor still mutates `state` and the
        // public reader sees a stale-by-one-tick copy.)
        std::thread::Builder::new()
            .name("tinypipe-state-mirror".into())
            .spawn(move || {
                let mut last = AgentStateView::default();
                loop {
                    if inner_alias.shutdown_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let cur = state.lock().unwrap().clone();
                    if cur != last {
                        *inner_alias.state.lock().unwrap() = cur.clone();
                        last = cur;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .expect("spawn state-mirror thread");

        info!("agent started");
        Agent { inner }
    }

    /// Read the current state — cheap, lock-and-copy.
    pub fn state(&self) -> AgentStateView {
        self.inner.state.lock().unwrap().clone()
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
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.inner.shutdown_flag.store(true, Ordering::SeqCst);
        let _ = self.inner.cmd_tx.send(AgentCommand::Shutdown);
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

/// Top-level supervisor task: drives the Disconnected → Discovering →
/// Connecting → Authenticated state machine, restarting from the top on any
/// non-fatal failure.
async fn supervisor_loop(
    state: Arc<Mutex<AgentStateView>>,
    token_store: Arc<dyn TokenStore + Send + Sync>,
    scanner: Box<dyn LinkLocalScanner>,
    mut cmd_rx: mpsc::UnboundedReceiver<AgentCommand>,
    shutdown: Arc<AtomicBool>,
) {
    let discovery = Discovery::new(scanner, DiscoveryConfig::default());

    loop {
        if shutdown.load(Ordering::Relaxed) {
            return;
        }

        // Drain any commands enqueued before the supervisor got to them
        // (e.g. `--token` was submitted while we were sleeping). The
        // session-task loop also drains commands; we just need to keep them
        // moving when no session is active.
        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_command_idle(cmd, &token_store, &state);
        }

        // 1. Discover.
        set_state(&state, |s| {
            if s.kind != AgentStateKind::Pairing {
                s.kind = AgentStateKind::Absent;
            }
        });
        let candidates = run_discovery(&discovery).await;
        let Some(candidate) = candidates.into_iter().next() else {
            // No JetKVM; back off.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                Some(cmd) = cmd_rx.recv() => {
                    handle_command_idle(cmd, &token_store, &state);
                },
            };
            continue;
        };

        // 2. Promote pending-placeholder token if any, then look up the token
        //    for this device_id.
        promote_pending_token(token_store.as_ref(), &candidate.device_id);
        let token = match token_store.load(&candidate.device_id) {
            Ok(t) => t,
            Err(TokenStoreError::NotFound(_)) => {
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message = None;
                });
                // Wait for the user to submit a token, or a few seconds, then
                // re-enumerate (the JetKVM may have moved).
                wait_for_token_or_timeout(&mut cmd_rx, &token_store, &state, &candidate).await;
                continue;
            }
            Err(e) => {
                warn!(error = %e, "keychain load failed; backing off");
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some(format!("keychain: {e}"));
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        // 3. Connect.
        set_state(&state, |s| {
            s.kind = AgentStateKind::Connecting;
            s.device_serial = candidate.device_id.clone();
            s.last_message = None;
        });
        let conn = match transport::open(&candidate, &token).await {
            Ok(c) => c,
            Err(TransportError::Unauthorized) => {
                warn!(device_id = %candidate.device_id, "token rejected; clearing and surfacing Pairing");
                let _ = token_store.forget(&candidate.device_id);
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message =
                        Some("JetKVM rejected the pairing token. Re-pair via the web UI.".into());
                });
                continue;
            }
            Err(TransportError::Forbidden) => {
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message =
                        Some("clipboard_sync is disabled on the JetKVM (toggle in web UI).".into());
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => {
                warn!(error = %e, "transport::open failed; retry shortly");
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some(format!("{e}"));
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        // 4. Persist the candidate to the cache so the next launch can skip
        //    discovery.
        if let Ok(mut cfg) = Config::load() {
            cfg.device_cache = Some(DeviceCache {
                device_id: candidate.device_id.clone(),
                interface: candidate.interface.clone(),
                link_local: candidate.peer.to_string(),
            });
            if let Err(e) = cfg.save() {
                warn!(error = %e, "failed to persist device_cache to config");
            }
        }

        set_state(&state, |s| {
            s.kind = AgentStateKind::Authenticated;
            s.device_serial = candidate.device_id.clone();
            s.last_message = None;
        });

        // 5. Hand off to the session task. It returns when the connection
        //    closes; we loop back to discover/connect.
        match run_session(conn, &mut cmd_rx, &token_store, &state).await {
            SessionExit::Shutdown => return,
            SessionExit::Reconnect => {
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Transient;
                    s.last_message = Some("reconnecting…".into());
                });
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            SessionExit::TokenInvalid => {
                let _ = token_store.forget(&candidate.device_id);
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Pairing;
                    s.device_serial = candidate.device_id.clone();
                    s.last_message = Some("JetKVM rotated the token; please re-pair.".into());
                });
            }
            SessionExit::ClipboardSyncDisabled => {
                set_state(&state, |s| {
                    s.kind = AgentStateKind::Absent;
                    s.last_message = Some("clipboard_sync was disabled on the JetKVM.".into());
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

async fn run_discovery(discovery: &Discovery) -> Vec<Candidate> {
    // First, try the cached candidate if any.
    let cached = Config::load().ok().and_then(|c| c.device_cache.clone());
    if let Some(cache) = cached {
        if let Ok(ll) = cache.link_local.parse::<std::net::Ipv6Addr>() {
            // Validate by /info-probing the cached address.
            if let Ok(info) =
                crate::discovery::probe_info(&cache.interface, ll, Duration::from_secs(2)).await
            {
                debug!(device_id = %info.device_id, "cached candidate responded");
                return vec![Candidate {
                    interface: cache.interface,
                    peer: ll,
                    device_id: info.device_id,
                }];
            }
        }
    }
    discovery.discover_candidates().await
}

async fn wait_for_token_or_timeout(
    cmd_rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    token_store: &Arc<dyn TokenStore + Send + Sync>,
    state: &Arc<Mutex<AgentStateView>>,
    candidate: &Candidate,
) {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return,
            Some(cmd) = cmd_rx.recv() => {
                handle_command_idle(cmd, token_store, state);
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
    state: &Arc<Mutex<AgentStateView>>,
) {
    match cmd {
        AgentCommand::SubmitToken { token, respond } => {
            let serial = state.lock().unwrap().device_serial.clone();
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
            let serial = state.lock().unwrap().device_serial.clone();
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
    state: &Arc<Mutex<AgentStateView>>,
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

    let peer = conn.peer.clone();
    let mut driver = ClipDriver::new(Arc::clone(&bridge), peer);
    let (tick_tx, mut tick_rx) = mpsc::unbounded_channel::<()>();
    let watcher = match bridge.spawn_watcher(tick_tx) {
        Ok(h) => Some(h),
        Err(e) => {
            warn!(error = %e, "clipboard watcher failed to start; outbound sync disabled");
            None
        }
    };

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
                    _ => handle_command_idle(cmd, token_store, state),
                }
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

fn set_state(state: &Arc<Mutex<AgentStateView>>, mutate: impl FnOnce(&mut AgentStateView)) {
    let mut g = state.lock().unwrap();
    let prev = g.kind.clone();
    mutate(&mut g);
    if prev != g.kind {
        info!(from = ?prev, to = ?g.kind, device_serial = %g.device_serial, "supervisor state changed");
    }
}

// Silence unused-import warnings for symbols that are only used by the
// integration paths (we use them for clarity / future-proofing).
#[allow(dead_code)]
fn _refs() {
    let _ = JetKvmInfo {
        product: String::new(),
        device_id: String::new(),
        protocol_version: 1,
    };
    let _ = RELAY_PORT;
    let _ = ClipV1Error::Protocol("");
}
