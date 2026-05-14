//! Fragmentation (§8) — split a sealed message into 62-byte frame payloads,
//! and reassemble inbound fragments into a single buffer for AEAD-Open.

use crate::frame::{Frame, Opcode, FRAME_MAX_PAYLOAD};
use crate::nack::{Error, Result};
use crate::session::MAX_MESSAGE_BYTES;

/// Slice a sealed message buffer into successive `Frame`s carrying `op`. The
/// final frame has `last_fragment = true`. Callers should set `ack_req`
/// themselves on the returned frames if they want to request an ack.
///
/// An empty input still yields one frame with `last_fragment = true` and an
/// empty payload — but in practice senders never call this with empty input
/// since even empty plaintexts seal to 16 bytes (the AEAD tag).
pub fn fragment(op: Opcode, sealed: &[u8]) -> Vec<Frame> {
    if sealed.is_empty() {
        return vec![Frame {
            opcode: op,
            last_fragment: true,
            ack_req: false,
            payload: Vec::new(),
        }];
    }
    let chunks: Vec<&[u8]> = sealed.chunks(FRAME_MAX_PAYLOAD).collect();
    let n = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| Frame {
            opcode: op,
            last_fragment: i == n - 1,
            ack_req: false,
            payload: chunk.to_vec(),
        })
        .collect()
}

/// Output of a successful `Reassembler::accept` call.
#[derive(Debug)]
pub enum Reassembled {
    /// More fragments expected.
    Incomplete,
    /// Full message assembled, ready for AEAD-Open.
    Complete { opcode: Opcode, sealed: Vec<u8> },
}

/// Accumulates frames of a single in-flight message and emits the fully-
/// reassembled buffer when the last fragment arrives.
///
/// One `Reassembler` instance covers one direction — keep separate instances
/// for inbound and outbound (though typically only inbound needs one).
#[derive(Default)]
pub struct Reassembler {
    in_flight: bool,
    opcode: Option<Opcode>,
    buf: Vec<u8>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume one frame. The caller is responsible for only passing frames
    /// whose opcode is part of a logical message (CLIPBOARD_WRITE / ACK / NACK
    /// in AUTH state); handshake / PING / PONG frames must not flow through
    /// here.
    ///
    /// On a mismatched opcode mid-message, an internal-state buffer overflow,
    /// or any protocol violation, the reassembler resets itself before
    /// returning the error.
    pub fn accept(&mut self, frame: Frame) -> Result<Reassembled> {
        if !self.in_flight {
            self.in_flight = true;
            self.opcode = Some(frame.opcode);
            self.buf.clear();
        } else if self.opcode != Some(frame.opcode) {
            self.reset();
            return Err(Error::Frame("opcode mismatch mid-message"));
        }

        if self.buf.len() + frame.payload.len() > MAX_MESSAGE_BYTES {
            self.reset();
            return Err(Error::Frame("reassembled message exceeds 256 KiB"));
        }
        self.buf.extend_from_slice(&frame.payload);

        if !frame.last_fragment {
            return Ok(Reassembled::Incomplete);
        }

        let opcode = self.opcode.expect("set above");
        let sealed = std::mem::take(&mut self.buf);
        self.in_flight = false;
        self.opcode = None;
        Ok(Reassembled::Complete { opcode, sealed })
    }

    /// Abandon any in-flight message. Called on liveness timeout, NACK, etc.
    pub fn reset(&mut self) {
        self.in_flight = false;
        self.opcode = None;
        self.buf.clear();
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_single_frame() {
        let frames = fragment(Opcode::ACK, &[0xAA; 16]);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].last_fragment);
        assert_eq!(frames[0].payload.len(), 16);
    }

    #[test]
    fn fragment_multi_frame() {
        let sealed = vec![0xCC; 200];
        let frames = fragment(Opcode::CLIPBOARD_WRITE, &sealed);
        // ceil(200 / 62) = 4
        assert_eq!(frames.len(), 4);
        for f in &frames[..3] {
            assert!(!f.last_fragment);
            assert_eq!(f.payload.len(), 62);
        }
        let last = frames.last().unwrap();
        assert!(last.last_fragment);
        assert_eq!(last.payload.len(), 200 - 3 * 62);
    }

    #[test]
    fn reassemble_roundtrip() {
        let sealed = (0..200u32).map(|i| (i % 256) as u8).collect::<Vec<_>>();
        let frames = fragment(Opcode::CLIPBOARD_WRITE, &sealed);
        let mut r = Reassembler::new();
        let mut got = None;
        for f in frames {
            match r.accept(f).unwrap() {
                Reassembled::Incomplete => {}
                Reassembled::Complete {
                    opcode,
                    sealed: out,
                } => {
                    assert_eq!(opcode, Opcode::CLIPBOARD_WRITE);
                    got = Some(out);
                }
            }
        }
        assert_eq!(got.unwrap(), sealed);
        assert!(!r.is_in_flight());
    }

    #[test]
    fn reassemble_rejects_mid_opcode_change() {
        let sealed = vec![0u8; 100];
        let frames = fragment(Opcode::CLIPBOARD_WRITE, &sealed);
        let mut r = Reassembler::new();
        r.accept(frames[0].clone()).unwrap();
        let mut bad = frames[1].clone();
        bad.opcode = Opcode::ACK;
        assert!(r.accept(bad).is_err());
        assert!(!r.is_in_flight()); // reset on error
    }
}
