//! Connection lifecycle runtime: owns the HID connection, drives handshakes,
//! enforces §5 timers (5 s PING cadence, 15 s liveness deadline), tracks 3-strike
//! AEAD failure → re-handshake, and reconnects on HID errors / USB rebind.
//!
//! Step 3 of the build plan: full §5 logic on a single thread, still CLI-driven.
//! Step 5+ moves the HID I/O onto a worker thread with channel forwarding.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, TryRecvError};
use tracing::{debug, error, info, warn};

use tinypipe_protocol::{
    fragment, message::ClipboardWrite, Direction, Error as ProtoError, Frame, NackReason, Opcode,
    Reassembled, Reassembler, Session, PROTOCOL_VERSION,
};

use crate::hid::{open_jetkvm, HidConn};
use crate::session::{handshake_with_timeout, SessionError};

/// Outward-facing connection state. UI / observers can subscribe to changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnState {
    /// HID device not open (initial state, or after an error / rebind).
    Disconnected,
    /// HID device open and handshake in progress.
    Connecting,
    /// Handshake complete; bidirectional clipboard sync is live.
    Authenticated,
}

/// Tunables exposed for tests and future config files.
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub token: [u8; 32],
    pub agent_version: u16,
    /// PING after this much outbound silence (§12).
    pub ping_interval: Duration,
    /// Drop session if this much inbound silence elapses (§12).
    pub liveness_deadline: Duration,
    /// Sleep this long between reconnect attempts when HID fails.
    pub reconnect_backoff: Duration,
    /// Per-step timeout for the handshake (HELLO/HELLO/AUTH/ACK).
    pub handshake_step_timeout: Duration,
    /// HID `read_timeout` value used to poll for inbound frames + timers.
    pub read_poll: Duration,
    /// Cooperative shutdown flag. Callers (typically the [`crate::agent`]
    /// wrapper) flip this to `true` to tell the runtime to break out of any
    /// blocking section and return [`RuntimeExitReason::Shutdown`] without
    /// waiting for the natural disconnect path.
    pub shutdown: Arc<AtomicBool>,
}

impl RuntimeConfig {
    pub fn new(token: [u8; 32]) -> Self {
        Self {
            token,
            agent_version: PROTOCOL_VERSION,
            ping_interval: Duration::from_secs(5),
            liveness_deadline: Duration::from_secs(15),
            reconnect_backoff: Duration::from_millis(500),
            handshake_step_timeout: Duration::from_secs(5),
            read_poll: Duration::from_millis(200),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Events the runtime emits up to the caller.
#[derive(Debug)]
pub enum RuntimeEvent {
    StateChanged(ConnState),
    ClipboardReceived(ClipboardWrite),
    Nack(NackReason),
    /// Non-fatal error log (e.g. transient HID open failure during reconnect).
    Warning(String),
}

/// Reason [`run_blocking`] returned. Lets the caller decide whether to
/// quit, prompt for a new token, etc.
#[must_use = "use the exit reason to decide whether to forget the keychain token"]
#[derive(Debug, Eq, PartialEq)]
pub enum RuntimeExitReason {
    /// Caller dropped `outbound_rx` — clean shutdown requested.
    Shutdown,
    /// JetKVM rejected our pairing token (BadHmac during handshake). The
    /// caller should clear the stored token and prompt the user to re-pair.
    TokenInvalid,
}

/// Run the runtime in a blocking loop on the current thread.
///
/// The runtime treats a `Disconnected` error on `outbound_rx` (i.e. the
/// caller drops the sender) as a shutdown signal and returns.
pub fn run_blocking(
    cfg: RuntimeConfig,
    outbound_rx: Receiver<ClipboardWrite>,
    mut on_event: impl FnMut(RuntimeEvent),
) -> RuntimeExitReason {
    let emit = &mut |e: RuntimeEvent| on_event(e);
    loop {
        if cfg.shutdown.load(Ordering::Relaxed) {
            return RuntimeExitReason::Shutdown;
        }
        emit(RuntimeEvent::StateChanged(ConnState::Connecting));

        let hid = match open_jetkvm() {
            Ok(c) => c,
            Err(e) => {
                emit(RuntimeEvent::Warning(format!("HID open: {e}")));
                emit(RuntimeEvent::StateChanged(ConnState::Disconnected));
                if sleep_or_stop(cfg.reconnect_backoff, &outbound_rx, &cfg.shutdown) {
                    return RuntimeExitReason::Shutdown;
                }
                continue;
            }
        };

        match drive_session(&cfg, &hid, &outbound_rx, emit) {
            Ok(SessionExit::Shutdown) => return RuntimeExitReason::Shutdown,
            Ok(SessionExit::TokenInvalid) => return RuntimeExitReason::TokenInvalid,
            Ok(SessionExit::Reconnect(reason)) => {
                emit(RuntimeEvent::Warning(format!("reconnect: {reason}")));
            }
            Err(e) => {
                // Any SessionError that escaped drive_session — surface as a
                // warning and force a reconnect.
                emit(RuntimeEvent::Warning(format!("session error: {e}")));
            }
        }
        // Fall through: HID dropped here; outer loop reopens.
        emit(RuntimeEvent::StateChanged(ConnState::Disconnected));
        if sleep_or_stop(cfg.reconnect_backoff, &outbound_rx, &cfg.shutdown) {
            return RuntimeExitReason::Shutdown;
        }
    }
}

enum SessionExit {
    /// Caller dropped `outbound_rx` — exit the runtime entirely.
    Shutdown,
    /// HID error, liveness expiry, 3-strike AEAD failure, NACK(token-rotated),
    /// or other reason that requires closing + reopening the HID device.
    Reconnect(String),
    /// JetKVM rejected our token (handshake `NACK(bad-hmac)`). No reason to
    /// retry — the stored token is stale.
    TokenInvalid,
}

/// Drive one session lifecycle on an already-open HID. Handles
/// handshake-restart-on-HELLO without reopening HID.
fn drive_session(
    cfg: &RuntimeConfig,
    hid: &HidConn,
    outbound_rx: &Receiver<ClipboardWrite>,
    emit: &mut dyn FnMut(RuntimeEvent),
) -> Result<SessionExit, SessionError> {
    loop {
        let (session, _nonce) = match handshake_with_timeout(
            hid,
            &cfg.token,
            cfg.agent_version,
            cfg.handshake_step_timeout,
        ) {
            Ok(ok) => ok,
            Err(SessionError::Hid(e)) => return Ok(SessionExit::Reconnect(format!("hid: {e}"))),
            Err(SessionError::HandshakeNack {
                reason: Some(NackReason::BadHmac),
            }) => {
                emit(RuntimeEvent::Nack(NackReason::BadHmac));
                return Ok(SessionExit::TokenInvalid);
            }
            Err(SessionError::HandshakeNack { reason }) => {
                if let Some(r) = reason {
                    emit(RuntimeEvent::Nack(r));
                }
                return Ok(SessionExit::Reconnect(format!(
                    "handshake NACK: {reason:?}"
                )));
            }
            Err(e) => return Ok(SessionExit::Reconnect(format!("handshake: {e}"))),
        };

        info!("AUTH established");
        emit(RuntimeEvent::StateChanged(ConnState::Authenticated));

        match run_auth_loop(cfg, hid, session, outbound_rx, emit)? {
            AuthExit::Shutdown => return Ok(SessionExit::Shutdown),
            AuthExit::Reconnect(reason) => return Ok(SessionExit::Reconnect(reason)),
            AuthExit::Rehandshake(reason) => {
                emit(RuntimeEvent::Warning(format!("re-handshaking: {reason}")));
                emit(RuntimeEvent::StateChanged(ConnState::Connecting));
                // Loop back to handshake on the same HID connection.
                continue;
            }
        }
    }
}

enum AuthExit {
    Shutdown,
    /// HID error / liveness expiry — outer loop should reopen.
    Reconnect(String),
    /// Inbound HELLO mid-AUTH (server-initiated restart) or 3-strike AEAD failure —
    /// re-handshake on the same HID connection.
    Rehandshake(String),
}

/// Post-handshake main loop: PING/PONG, CLIPBOARD_WRITE / ACK / NACK, plus
/// outbound clipboard sends drained from `outbound_rx`.
fn run_auth_loop(
    cfg: &RuntimeConfig,
    hid: &HidConn,
    mut session: Session,
    outbound_rx: &Receiver<ClipboardWrite>,
    emit: &mut dyn FnMut(RuntimeEvent),
) -> Result<AuthExit, SessionError> {
    let mut last_inbound = Instant::now();
    let mut last_outbound = Instant::now();
    let mut consecutive_aead_failures: u8 = 0;
    let mut reassembler = Reassembler::new();

    loop {
        // Cooperative shutdown — bail immediately on signal.
        if cfg.shutdown.load(Ordering::Relaxed) {
            return Ok(AuthExit::Shutdown);
        }

        let now = Instant::now();

        // §12 liveness deadline.
        if now.duration_since(last_inbound) > cfg.liveness_deadline {
            return Ok(AuthExit::Reconnect(format!(
                "liveness deadline expired ({} s of inbound silence)",
                cfg.liveness_deadline.as_secs()
            )));
        }
        // §12 PING cadence.
        if now.duration_since(last_outbound) >= cfg.ping_interval {
            send_simple(hid, Opcode::PING)?;
            last_outbound = Instant::now();
            debug!("sent PING");
        }

        // Drain pending outbound clipboard writes opportunistically.
        loop {
            match outbound_rx.try_recv() {
                Ok(cw) => match send_clipboard(hid, &mut session, &cw) {
                    Ok(()) => {
                        last_outbound = Instant::now();
                    }
                    Err(SessionError::Hid(e)) => {
                        return Ok(AuthExit::Reconnect(format!("hid write: {e}")));
                    }
                    Err(e) => return Err(e),
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(AuthExit::Shutdown),
            }
        }

        // Read with a short poll timeout so timers stay responsive.
        let poll_ms = i32::try_from(cfg.read_poll.as_millis()).unwrap_or(i32::MAX);
        let frame = match hid.read_frame(poll_ms) {
            Ok(opt) => opt,
            Err(e) => return Ok(AuthExit::Reconnect(format!("hid read: {e}"))),
        };
        let Some(frame) = frame else {
            continue;
        };
        last_inbound = Instant::now();

        match frame.opcode {
            Opcode::PING => {
                send_simple(hid, Opcode::PONG)?;
                last_outbound = Instant::now();
                debug!("PING → PONG");
            }
            Opcode::PONG => {
                debug!("received PONG");
            }
            Opcode::HELLO => {
                // §5: inbound HELLO at any state means "drop everything and
                // restart". Drop session, then re-handshake on the same HID.
                return Ok(AuthExit::Rehandshake(
                    "received HELLO from JetKVM mid-AUTH".to_string(),
                ));
            }
            Opcode::CLIPBOARD_WRITE | Opcode::ACK | Opcode::NACK => {
                match reassembler.accept(frame) {
                    Ok(Reassembled::Incomplete) => {}
                    Ok(Reassembled::Complete { opcode, sealed }) => {
                        match handle_aead_message(&mut session, opcode, &sealed, emit) {
                            Ok(()) => {
                                consecutive_aead_failures = 0;
                            }
                            Err(SessionError::Protocol(ProtoError::Aead(_))) => {
                                consecutive_aead_failures += 1;
                                warn!(
                                    consecutive_aead_failures,
                                    "AEAD-Open failed; sending NACK(decrypt-failed)"
                                );
                                // §5: send encrypted NACK on AEAD failure.
                                let _ = send_nack_encrypted(
                                    hid,
                                    &mut session,
                                    NackReason::DecryptFailed,
                                );
                                last_outbound = Instant::now();
                                if consecutive_aead_failures >= 3 {
                                    return Ok(AuthExit::Rehandshake(
                                        "3 consecutive AEAD failures".to_string(),
                                    ));
                                }
                            }
                            Err(SessionError::Protocol(ProtoError::Nack { reason, .. })) => {
                                // Body-level NACK reasons (e.g. BadMime) — emit
                                // an encrypted NACK with the right reason.
                                let _ = send_nack_encrypted(hid, &mut session, reason);
                                last_outbound = Instant::now();
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(_) => {
                        // Opcode mismatch mid-message or size overflow.
                        let _ = send_nack_encrypted(hid, &mut session, NackReason::Protocol);
                        last_outbound = Instant::now();
                    }
                }
            }
            other => {
                warn!(opcode = other.as_byte(), "ignoring unknown opcode");
            }
        }
    }
}

/// Send a payload-less, unauthenticated frame (PING / PONG).
fn send_simple(hid: &HidConn, op: Opcode) -> Result<(), SessionError> {
    hid.write_frame(&Frame {
        opcode: op,
        last_fragment: true,
        ack_req: false,
        payload: Vec::new(),
    })?;
    Ok(())
}

fn send_clipboard(
    hid: &HidConn,
    session: &mut Session,
    cw: &ClipboardWrite,
) -> Result<(), SessionError> {
    let plaintext = cw.marshal()?;
    let sealed = session.seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &plaintext)?;
    for frame in fragment(Opcode::CLIPBOARD_WRITE, &sealed) {
        hid.write_frame(&frame)?;
    }
    Ok(())
}

fn send_nack_encrypted(
    hid: &HidConn,
    session: &mut Session,
    reason: NackReason,
) -> Result<(), SessionError> {
    let sealed = session.seal(Direction::HostToDevice, Opcode::NACK, &[reason.as_u8()])?;
    for frame in fragment(Opcode::NACK, &sealed) {
        hid.write_frame(&frame)?;
    }
    Ok(())
}

/// AEAD-Open the reassembled message and dispatch by opcode.
fn handle_aead_message(
    session: &mut Session,
    opcode: Opcode,
    sealed: &[u8],
    emit: &mut dyn FnMut(RuntimeEvent),
) -> Result<(), SessionError> {
    let plaintext = session.open(Direction::DeviceToHost, opcode, sealed)?;
    match opcode {
        Opcode::ACK => {
            debug!(plaintext_len = plaintext.len(), "received ACK");
        }
        Opcode::NACK => {
            if let Some(reason) = plaintext.first().copied().and_then(NackReason::from_u8) {
                warn!(?reason, "received NACK");
                emit(RuntimeEvent::Nack(reason));
                if reason == NackReason::TokenRotated {
                    // §5: token-rotated → drop to UNAUTH. We'll return Err
                    // wrapping Protocol::Nack so the caller re-handshakes.
                    return Err(SessionError::Protocol(ProtoError::Nack {
                        reason,
                        msg: "token rotated",
                    }));
                }
            }
        }
        Opcode::CLIPBOARD_WRITE => {
            let cw = ClipboardWrite::unmarshal(&plaintext)?;
            emit(RuntimeEvent::ClipboardReceived(cw));
        }
        other => {
            error!(opcode = other.as_byte(), "unexpected AEAD opcode");
        }
    }
    Ok(())
}

/// Sleep up to `dur`, but return `true` early if `outbound_rx` is closed
/// (caller dropped the sender) or if the shutdown flag is set.
fn sleep_or_stop(
    dur: Duration,
    outbound_rx: &Receiver<ClipboardWrite>,
    shutdown: &AtomicBool,
) -> bool {
    if shutdown.load(Ordering::Relaxed) {
        return true;
    }
    match outbound_rx.recv_timeout(dur) {
        // Got a clipboard write while disconnected — drop it; we're not in AUTH.
        Ok(_) => shutdown.load(Ordering::Relaxed),
        Err(RecvTimeoutError::Timeout) => shutdown.load(Ordering::Relaxed),
        Err(RecvTimeoutError::Disconnected) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_or_stop_returns_false_on_timeout() {
        let (_tx, rx) = crossbeam_channel::unbounded::<ClipboardWrite>();
        let shutdown = AtomicBool::new(false);
        let start = Instant::now();
        let stop = sleep_or_stop(Duration::from_millis(50), &rx, &shutdown);
        assert!(!stop);
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn sleep_or_stop_returns_true_when_sender_dropped() {
        let (tx, rx) = crossbeam_channel::unbounded::<ClipboardWrite>();
        drop(tx);
        let shutdown = AtomicBool::new(false);
        let stop = sleep_or_stop(Duration::from_secs(60), &rx, &shutdown);
        assert!(stop, "dropping sender should signal shutdown");
    }

    #[test]
    fn sleep_or_stop_returns_true_when_shutdown_flag_set() {
        let (_tx, rx) = crossbeam_channel::unbounded::<ClipboardWrite>();
        let shutdown = AtomicBool::new(true);
        let start = Instant::now();
        let stop = sleep_or_stop(Duration::from_secs(60), &rx, &shutdown);
        assert!(stop, "shutdown flag should cause immediate return");
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "shutdown flag should bypass the sleep, not wait it out"
        );
    }

    #[test]
    fn sleep_or_stop_drops_inflight_clipboard_write() {
        let (tx, rx) = crossbeam_channel::unbounded::<ClipboardWrite>();
        let cw = ClipboardWrite { formats: vec![] };
        tx.send(cw).unwrap();
        let shutdown = AtomicBool::new(false);
        let stop = sleep_or_stop(Duration::from_secs(60), &rx, &shutdown);
        assert!(!stop);
        assert!(rx.is_empty(), "the sent message should have been drained");
    }

    #[test]
    fn config_defaults_make_sense() {
        let cfg = RuntimeConfig::new([0u8; 32]);
        assert_eq!(cfg.ping_interval, Duration::from_secs(5));
        assert_eq!(cfg.liveness_deadline, Duration::from_secs(15));
        assert!(cfg.liveness_deadline > cfg.ping_interval);
        assert!(cfg.read_poll < cfg.ping_interval);
        assert!(cfg.read_poll < cfg.liveness_deadline);
    }
}
