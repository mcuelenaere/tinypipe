//! Pairing token: 32 raw bytes, displayed as RFC 4648 base32 without padding
//! (52 characters). Decoding is case-insensitive and tolerates hyphens.
//!
//! Matches the token format of the original device-side Go implementation
//! (the JetKVM fork's `internal/clipboard/token.go`).

use data_encoding::BASE32_NOPAD;
use thiserror::Error;

/// Raw token length in bytes (256 bits of entropy).
pub const TOKEN_LEN: usize = 32;

#[derive(Error, Debug, Eq, PartialEq)]
pub enum TokenError {
    #[error("getrandom failed")]
    Random,
    #[error("base32 decode failed")]
    BadEncoding,
    #[error("decoded token is not {TOKEN_LEN} bytes (got {0})")]
    BadLength(usize),
}

/// Generate a fresh 32-byte token using the platform RNG (`getrandom`).
/// Returns the raw bytes and their RFC 4648 base32 (no-padding) string form.
pub fn generate_token() -> Result<([u8; TOKEN_LEN], String), TokenError> {
    let mut raw = [0u8; TOKEN_LEN];
    getrandom::fill(&mut raw).map_err(|_| TokenError::Random)?;
    let encoded = BASE32_NOPAD.encode(&raw);
    Ok((raw, encoded))
}

/// Decode a base32 token (with or without hyphens, any case) into its 32 raw
/// bytes. Matches the Go reference: strip `-`, upper-case, decode.
pub fn decode_token(encoded: &str) -> Result<[u8; TOKEN_LEN], TokenError> {
    let cleaned: String = encoded
        .bytes()
        .filter(|b| *b != b'-')
        .map(|b| b.to_ascii_uppercase())
        .map(char::from)
        .collect();
    let bytes = BASE32_NOPAD
        .decode(cleaned.as_bytes())
        .map_err(|_| TokenError::BadEncoding)?;
    if bytes.len() != TOKEN_LEN {
        return Err(TokenError::BadLength(bytes.len()));
    }
    let mut raw = [0u8; TOKEN_LEN];
    raw.copy_from_slice(&bytes);
    Ok(raw)
}

/// Group a base32 token into 5-character chunks joined by hyphens for
/// human-readable display. Idempotent — accepts already-formatted input.
pub fn format_token_for_display(encoded: &str) -> String {
    let cleaned: String = encoded
        .bytes()
        .filter(|b| *b != b'-')
        .map(|b| b.to_ascii_uppercase())
        .map(char::from)
        .collect();
    if cleaned.len() <= 5 {
        return cleaned;
    }
    let mut out = String::with_capacity(cleaned.len() + cleaned.len() / 5);
    for (i, chunk) in cleaned.as_bytes().chunks(5).enumerate() {
        if i > 0 {
            out.push('-');
        }
        // `chunk` is always ASCII base32 alphabet, so the conversion never fails.
        out.push_str(std::str::from_utf8(chunk).expect("base32 alphabet is ASCII"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_random_token() {
        let (raw, encoded) = generate_token().unwrap();
        assert_eq!(encoded.len(), 52); // 32 bytes → ceil(32*8/5) = 52 base32 chars
        let decoded = decode_token(&encoded).unwrap();
        assert_eq!(raw, decoded);
    }

    #[test]
    fn decode_case_insensitive_and_hyphen_tolerant() {
        let (raw, encoded) = generate_token().unwrap();
        let formatted = format_token_for_display(&encoded);
        assert!(formatted.contains('-'));
        let decoded = decode_token(&formatted.to_lowercase()).unwrap();
        assert_eq!(raw, decoded);
    }

    #[test]
    fn format_groups_in_fives() {
        let token = "AAAAABBBBBCCCCCDDDDD"; // 20 chars
        let formatted = format_token_for_display(token);
        assert_eq!(formatted, "AAAAA-BBBBB-CCCCC-DDDDD");
    }

    #[test]
    fn decode_rejects_wrong_length() {
        let err = decode_token("AAAA").unwrap_err();
        assert!(matches!(err, TokenError::BadLength(_)));
    }

    #[test]
    fn decode_rejects_non_base32() {
        let err = decode_token("!!!!").unwrap_err();
        assert_eq!(err, TokenError::BadEncoding);
    }
}
