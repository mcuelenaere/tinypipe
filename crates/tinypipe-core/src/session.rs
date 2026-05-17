//! Drive the JetKVM handshake (§6) to completion and return a ready-to-use
//! [`tinypipe_protocol::Session`].
//!
//! For step 2 of the build plan this is intentionally a straight-line driver,
//! not the full UNAUTH/AUTH state machine described in §5. The full machine
//! (5 s PING cadence, 15 s liveness deadline, reconnect on rebind, NACK
//! handling) lands in step 3.

use std::time::{Duration, Instant};

use thiserror::Error;
use tracing::{debug, info};

use tinypipe_protocol::{
    compute_auth_hmac, Error as ProtoError, Frame, HelloPayload, NackReason, Opcode, Session,
    HMAC_LEN, NONCE_LEN, PROTOCOL_VERSION,
};

use crate::hid::{HidConn, HidError};

#[derive(Error, Debug)]
pub enum SessionError {
    #[error("hid: {0}")]
    Hid(#[from] HidError),

    #[error("protocol: {0}")]
    Protocol(#[from] ProtoError),

    #[error("handshake timed out waiting for {step}")]
    Timeout { step: &'static str },

    #[error("expected opcode {expected:?}, got {got:?}")]
    UnexpectedOpcode { expected: Opcode, got: Opcode },

    #[error("JetKVM advertised protocol_version={got}, we speak {PROTOCOL_VERSION}")]
    VersionMismatch { got: u16 },

    #[error("JetKVM HELLO carried {got}-byte nonce, expected {NONCE_LEN}")]
    BadNonceLength { got: usize },

    #[error("JetKVM NACKed the handshake: reason {reason:?}")]
    HandshakeNack { reason: Option<NackReason> },

    #[error("handshake fragment was not last_fragment; got multi-frame HELLO/AUTH/ACK")]
    UnexpectedFragmentation,
}

/// Read one frame, blocking up to `deadline`. Returns `Err(Timeout)` if the
/// deadline elapses before a frame arrives.
fn read_until(hid: &HidConn, deadline: Instant, step: &'static str) -> Result<Frame, SessionError> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(SessionError::Timeout { step });
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        if let Some(frame) = hid.read_frame(timeout_ms)? {
            return Ok(frame);
        }
        // Read returned 0 (timeout from hidapi side). Loop again until our own
        // deadline elapses — guards against spurious wakeups.
    }
}

/// Drive the 4-step handshake. Returns a [`Session`] with both AEAD instances
/// and per-direction counters initialised, plus the JetKVM's HELLO nonce (kept
/// so callers can re-derive keys or log it).
///
/// Uses a 5-second timeout per step (JetKVM responds within a few ms in
/// practice). For configurable timeouts use [`handshake_with_timeout`].
pub fn handshake(
    hid: &HidConn,
    token: &[u8; 32],
    agent_version: u16,
) -> Result<(Session, [u8; NONCE_LEN]), SessionError> {
    handshake_with_timeout(hid, token, agent_version, Duration::from_secs(5))
}

/// Like [`handshake`] but with a caller-controlled per-step timeout.
pub fn handshake_with_timeout(
    hid: &HidConn,
    token: &[u8; 32],
    agent_version: u16,
    step_timeout: Duration,
) -> Result<(Session, [u8; NONCE_LEN]), SessionError> {
    // Step 1: agent → JetKVM HELLO.
    let agent_hello = HelloPayload {
        version: agent_version,
        nonce: Vec::new(),
    };
    let frame = Frame {
        opcode: Opcode::HELLO,
        last_fragment: true,
        ack_req: false,
        payload: agent_hello.marshal(),
    };
    hid.write_frame(&frame)?;
    debug!("sent agent HELLO (version {agent_version})");

    // Step 2: JetKVM → agent HELLO. Allow up to 5 s — JetKVM responds instantly
    // when the channel is idle; if we don't hear back in 5 s something is
    // wrong (or another process is sitting on the hidraw device).
    let deadline = Instant::now() + step_timeout;
    let resp = read_until(hid, deadline, "JetKVM HELLO")?;
    if resp.opcode != Opcode::HELLO {
        return Err(SessionError::UnexpectedOpcode {
            expected: Opcode::HELLO,
            got: resp.opcode,
        });
    }
    if !resp.last_fragment {
        return Err(SessionError::UnexpectedFragmentation);
    }
    let jkvm_hello = HelloPayload::unmarshal(&resp.payload)?;
    if jkvm_hello.version != PROTOCOL_VERSION {
        return Err(SessionError::VersionMismatch {
            got: jkvm_hello.version,
        });
    }
    if jkvm_hello.nonce.len() != NONCE_LEN {
        return Err(SessionError::BadNonceLength {
            got: jkvm_hello.nonce.len(),
        });
    }
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&jkvm_hello.nonce);
    debug!("received JetKVM HELLO (nonce ok)");

    // Step 3: agent → JetKVM AUTH = HMAC-SHA256(token, "auth" || nonce).
    let mac = compute_auth_hmac(token, &nonce);
    debug_assert_eq!(mac.len(), HMAC_LEN);
    let frame = Frame {
        opcode: Opcode::AUTH,
        last_fragment: true,
        ack_req: false,
        payload: mac.to_vec(),
    };
    hid.write_frame(&frame)?;
    debug!("sent AUTH HMAC");

    // Step 4: JetKVM → agent ACK (empty payload — pre-AEAD; cleartext in this
    // direction transition) OR NACK(reason).
    //
    // The spec puts the ACK *at the boundary* of UNAUTH → AUTH. The Go
    // reference sends it AEAD-sealed; this matches §5 ("send ACK (empty)"
    // followed immediately by `state := AUTH`). To accept that ACK, we derive
    // the session keys NOW and AEAD-open the next frame.
    let session = Session::derive(token, &nonce)?;
    let deadline = Instant::now() + step_timeout;
    let resp = read_until(hid, deadline, "JetKVM ACK")?;

    match resp.opcode {
        Opcode::ACK => {
            // Empty plaintext seals to 16 bytes (just the tag).
            let mut sess = session;
            let _ = sess.open(
                tinypipe_protocol::Direction::DeviceToHost,
                Opcode::ACK,
                &resp.payload,
            )?;
            info!("handshake complete, transitioned to AUTH");
            Ok((sess, nonce))
        }
        Opcode::NACK => {
            // NACK during handshake is cleartext (UNAUTH state) — §4 says the
            // payload is a single u8 reason byte.
            let reason = resp.payload.first().copied().and_then(NackReason::from_u8);
            Err(SessionError::HandshakeNack { reason })
        }
        other => Err(SessionError::UnexpectedOpcode {
            expected: Opcode::ACK,
            got: other,
        }),
    }
}
