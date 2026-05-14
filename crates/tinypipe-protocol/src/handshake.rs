//! Handshake (§6): HELLO payload (de)serialization and the HMAC-SHA256
//! authenticator computed by the agent over `"auth" || nonce`.

use hmac::{Hmac, Mac};
use nom::{bytes::complete::tag, combinator::rest, number::complete::le_u16, Parser};
use sha2::Sha256;

use crate::nack::{Error, Result};

type HmacSha256 = Hmac<Sha256>;

/// 4-byte ASCII magic prefixed to every HELLO payload.
pub const HELLO_MAGIC: &[u8; 4] = b"JKVM";

/// v1 wire version.
pub const PROTOCOL_VERSION: u16 = 1;

/// 16-byte random nonce JetKVM emits in HELLO.
pub const NONCE_LEN: usize = 16;

/// HMAC-SHA256 output length.
pub const HMAC_LEN: usize = 32;

/// ASCII context string prefixed to the nonce when computing the AUTH HMAC.
pub const HMAC_CONTEXT: &[u8; 4] = b"auth";

/// HELLO frame payload.
///
/// The agent emits one in step 1 with `nonce = []`. The JetKVM emits one in
/// step 2 with a 16-byte random nonce.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelloPayload {
    /// Protocol version (server) or agent version (client). LE u16 on the wire.
    pub version: u16,
    /// 16 bytes when sent by JetKVM, empty when sent by agent.
    pub nonce: Vec<u8>,
}

impl HelloPayload {
    /// Encode the payload. Includes the 4-byte `"JKVM"` magic prefix.
    pub fn marshal(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 2 + self.nonce.len());
        out.extend_from_slice(HELLO_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.nonce);
        out
    }

    /// Decode a HELLO payload. Requires the `"JKVM"` magic prefix.
    pub fn unmarshal(data: &[u8]) -> Result<Self> {
        // Length check first so we can distinguish "too short" from "wrong magic".
        if data.len() < 6 {
            return Err(Error::Hello("payload too short"));
        }
        let parsed = (
            tag::<_, _, nom::error::Error<&[u8]>>(HELLO_MAGIC.as_slice()),
            le_u16,
            rest,
        )
            .parse(data);
        match parsed {
            Ok((_, (_, version, nonce))) => Ok(HelloPayload {
                version,
                nonce: nonce.to_vec(),
            }),
            Err(_) => Err(Error::Hello("missing JKVM magic")),
        }
    }
}

/// Compute `HMAC-SHA256(token, "auth" || nonce)`. Token must be the 32 raw
/// bytes (not the base32 string).
pub fn compute_auth_hmac(token: &[u8], nonce: &[u8]) -> [u8; HMAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(token).expect("HMAC-SHA256 accepts any key length");
    mac.update(HMAC_CONTEXT);
    mac.update(nonce);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; HMAC_LEN];
    out.copy_from_slice(&result);
    out
}

/// Constant-time verify that `got == HMAC-SHA256(token, "auth" || nonce)`.
pub fn verify_auth_hmac(token: &[u8], nonce: &[u8], got: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(token).expect("HMAC-SHA256 accepts any key length");
    mac.update(HMAC_CONTEXT);
    mac.update(nonce);
    mac.verify_slice(got).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_roundtrip_with_nonce() {
        let p = HelloPayload {
            version: PROTOCOL_VERSION,
            nonce: (0..16).collect(),
        };
        let bytes = p.marshal();
        assert_eq!(&bytes[..4], HELLO_MAGIC);
        assert_eq!(bytes[4], 1); // LE u16(1) -> [0x01, 0x00]
        assert_eq!(bytes[5], 0);
        assert_eq!(bytes.len(), 4 + 2 + 16);
        let d = HelloPayload::unmarshal(&bytes).unwrap();
        assert_eq!(d, p);
    }

    #[test]
    fn hello_agent_no_nonce() {
        let p = HelloPayload {
            version: 7,
            nonce: vec![],
        };
        let bytes = p.marshal();
        assert_eq!(bytes.len(), 6);
        let d = HelloPayload::unmarshal(&bytes).unwrap();
        assert_eq!(d, p);
    }

    #[test]
    fn hello_rejects_short_payload() {
        assert!(HelloPayload::unmarshal(&[]).is_err());
        assert!(HelloPayload::unmarshal(b"JKV").is_err());
        assert!(HelloPayload::unmarshal(b"WRONG\0").is_err());
    }
}
