//! Session keys + per-message AEAD (§7, §8).
//!
//! After a successful handshake, both sides derive two independent ChaCha20-
//! Poly1305 keys via HKDF-SHA256 (RFC 5869). Each direction has its own
//! `message_seq` counter, which forms the 12-byte AEAD nonce. The single byte
//! of AAD is the opcode bits with flag bits cleared (`opcode << 3`).

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Key, Nonce,
};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::frame::Opcode;
use crate::handshake::NONCE_LEN;
use crate::nack::{Error, Result};

const KEY_LEN: usize = 32;
const HKDF_INFO_D2H: &[u8] = b"jetkvm-clipboard-v1 d2h";
const HKDF_INFO_H2D: &[u8] = b"jetkvm-clipboard-v1 h2d";

/// Constant per-message tag overhead. Equals 16 for ChaCha20-Poly1305.
pub const AEAD_OVERHEAD: usize = 16;

/// Per-message ciphertext+tag cap. Plaintext cap is `MAX_MESSAGE_BYTES - AEAD_OVERHEAD`
/// (i.e. exactly 256 KiB).
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024 + AEAD_OVERHEAD;

/// Selects which of the two HKDF-derived keys is used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Sealed by JetKVM, opened by agent.
    DeviceToHost,
    /// Sealed by agent, opened by JetKVM.
    HostToDevice,
}

impl Direction {
    fn index(self) -> usize {
        match self {
            Direction::DeviceToHost => 0,
            Direction::HostToDevice => 1,
        }
    }
}

/// Holds the two AEAD instances and the per-direction `message_seq` counters
/// derived from a successful handshake.
pub struct Session {
    aead_d2h: ChaCha20Poly1305,
    aead_h2d: ChaCha20Poly1305,
    seq_out: [u64; 2],
    seq_in: [u64; 2],
}

impl Session {
    /// Run the handshake's HKDF step and return a ready-to-use session.
    /// Counters start at 1, matching §7 and the Go reference.
    ///
    /// `token` must be 32 raw bytes (not base32). `nonce` must be 16 bytes
    /// (the JetKVM HELLO nonce).
    pub fn derive(token: &[u8], nonce: &[u8]) -> Result<Self> {
        if nonce.len() != NONCE_LEN {
            return Err(Error::Handshake("nonce must be 16 bytes"));
        }
        let hk = Hkdf::<Sha256>::new(Some(nonce), token);

        let mut k_d2h = [0u8; KEY_LEN];
        hk.expand(HKDF_INFO_D2H, &mut k_d2h)
            .map_err(|_| Error::Hkdf("expand d2h"))?;
        let mut k_h2d = [0u8; KEY_LEN];
        hk.expand(HKDF_INFO_H2D, &mut k_h2d)
            .map_err(|_| Error::Hkdf("expand h2d"))?;

        let aead_d2h = ChaCha20Poly1305::new(Key::from_slice(&k_d2h));
        let aead_h2d = ChaCha20Poly1305::new(Key::from_slice(&k_h2d));

        Ok(Session {
            aead_d2h,
            aead_h2d,
            seq_out: [1, 1],
            seq_in: [1, 1],
        })
    }

    /// Encrypt one logical message and advance the outbound counter for `dir`.
    /// Returns `ciphertext || tag` (length `plaintext.len() + 16`).
    pub fn seal(&mut self, dir: Direction, op: Opcode, plaintext: &[u8]) -> Result<Vec<u8>> {
        let i = dir.index();
        let seq = self.seq_out[i];
        self.seq_out[i] = seq + 1;
        let nonce_bytes = nonce_for(seq);
        let aad = [op.aad()];
        let aead = self.aead_for(dir);
        aead.encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| Error::Aead("seal failed"))
    }

    /// Verify and decrypt one logical message. The inbound counter for `dir`
    /// is advanced only on success.
    pub fn open(&mut self, dir: Direction, op: Opcode, sealed: &[u8]) -> Result<Vec<u8>> {
        let i = dir.index();
        let seq = self.seq_in[i];
        let nonce_bytes = nonce_for(seq);
        let aad = [op.aad()];
        let aead = self.aead_for(dir);
        let plaintext = aead
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| Error::Aead("open failed"))?;
        self.seq_in[i] = seq + 1;
        Ok(plaintext)
    }

    /// Next outbound sequence number for the given direction (for tests / debug).
    pub fn outbound_seq(&self, dir: Direction) -> u64 {
        self.seq_out[dir.index()]
    }

    /// Next inbound sequence number for the given direction (for tests / debug).
    pub fn inbound_seq(&self, dir: Direction) -> u64 {
        self.seq_in[dir.index()]
    }

    fn aead_for(&self, dir: Direction) -> &ChaCha20Poly1305 {
        match dir {
            Direction::DeviceToHost => &self.aead_d2h,
            Direction::HostToDevice => &self.aead_h2d,
        }
    }
}

/// Construct the 12-byte ChaCha20-Poly1305 nonce: `LE64(seq) || 0x00 * 4`.
fn nonce_for(seq: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..8].copy_from_slice(&seq.to_le_bytes());
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip() {
        let token = [0u8; 32];
        let nonce = [1u8; 16];
        let mut s = Session::derive(&token, &nonce).unwrap();
        let mut r = Session::derive(&token, &nonce).unwrap();

        let pt = b"hello world".to_vec();
        let sealed = s
            .seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &pt)
            .unwrap();
        assert_eq!(sealed.len(), pt.len() + AEAD_OVERHEAD);
        let opened = r
            .open(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &sealed)
            .unwrap();
        assert_eq!(opened, pt);

        // Counters advanced on both sides
        assert_eq!(s.outbound_seq(Direction::HostToDevice), 2);
        assert_eq!(r.inbound_seq(Direction::HostToDevice), 2);
    }

    #[test]
    fn open_rejects_wrong_aad() {
        let token = [2u8; 32];
        let nonce = [3u8; 16];
        let mut s = Session::derive(&token, &nonce).unwrap();
        let mut r = Session::derive(&token, &nonce).unwrap();
        let sealed = s
            .seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, b"x")
            .unwrap();
        assert!(r
            .open(Direction::HostToDevice, Opcode::ACK, &sealed)
            .is_err());
        // Counter NOT advanced on failure
        assert_eq!(r.inbound_seq(Direction::HostToDevice), 1);
    }
}
