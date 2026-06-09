//! Wire MIME normalization and sanity validation.
//!
//! The wire carries real, canonical IANA MIME types verbatim
//! (`image/jpeg`, `text/rtf`, `application/pdf`, …). There is no
//! protocol-level allow-list: each endpoint maps its native clipboard
//! formats to canonical MIMEs on read and back on write, and a receiver
//! simply drops representations it can't render. Presentation-layer
//! restrictions — like the browser's Async Clipboard API only accepting
//! a handful of types natively and needing the `"web <mime>"` custom-format
//! prefix for the rest — live at that edge, not on the wire.
//!
//! [`is_valid_mime`] is a *sanity* check, not policy: it rejects strings
//! that aren't shaped like a MIME type at all, so garbage never crosses
//! the wire or reaches an OS clipboard API.

/// The bare MIME type with any parameter (`;charset=utf-8`, etc.) stripped,
/// surrounding whitespace trimmed, and the type lower-cased for
/// case-insensitive matching. The single normalization helper shared by the
/// validator here and the agent's compression/clipboard logic.
pub fn bare_mime(mime: &str) -> String {
    let core = match mime.find(';') {
        Some(i) => &mime[..i],
        None => mime,
    };
    core.trim().to_ascii_lowercase()
}

/// Maximum accepted length for a full MIME string (including parameters).
/// Generous for real types; small enough to bound log lines and lookups.
const MAX_MIME_LEN: usize = 255;

/// Returns `true` iff `mime` is shaped like a real MIME type:
/// `type/subtype` with both sides non-empty RFC 2045 tokens, optionally
/// followed by `;parameters`, and at most [`MAX_MIME_LEN`] bytes total.
///
/// Case-insensitive (validation happens on the [`bare_mime`] form). Note
/// the Web Clipboard API's `"web <mime>"` custom-format prefix is *not*
/// valid here — the space fails the token rule. That prefix is a
/// browser-side encoding the frontend applies after the wire.
pub fn is_valid_mime(mime: &str) -> bool {
    if mime.len() > MAX_MIME_LEN {
        return false;
    }
    let bare = bare_mime(mime);
    let Some((ty, subty)) = bare.split_once('/') else {
        return false;
    };
    let is_token = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    is_token(ty) && is_token(subty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_mimes() {
        assert!(is_valid_mime("text/plain"));
        assert!(is_valid_mime("text/plain;charset=utf-8"));
        assert!(is_valid_mime("text/plain; charset=utf-8"));
        assert!(is_valid_mime("text/html"));
        assert!(is_valid_mime("image/png"));
        assert!(is_valid_mime("image/jpeg"));
        assert!(is_valid_mime("image/svg+xml"));
        assert!(is_valid_mime("text/rtf"));
        assert!(is_valid_mime("text/uri-list"));
        assert!(is_valid_mime("application/pdf"));
        assert!(is_valid_mime("application/vnd.oasis.opendocument.text"));
    }

    #[test]
    fn case_insensitive_for_bare_type() {
        assert!(is_valid_mime("Text/Plain"));
        assert!(is_valid_mime("IMAGE/PNG"));
    }

    #[test]
    fn rejects_non_mime_shapes() {
        assert!(!is_valid_mime(""));
        assert!(!is_valid_mime("noslash"));
        assert!(!is_valid_mime("text/"));
        assert!(!is_valid_mime("/plain"));
        assert!(!is_valid_mime("/"));
    }

    #[test]
    fn rejects_web_custom_format_prefix() {
        // "web image/jpeg" is the browser's ClipboardItem encoding, not a
        // wire MIME — the embedded space fails the token rule.
        assert!(!is_valid_mime("web text/markdown"));
        assert!(!is_valid_mime("web "));
    }

    #[test]
    fn rejects_extra_slashes_and_bad_chars() {
        assert!(!is_valid_mime("a/b/c"));
        assert!(!is_valid_mime("text /plain"));
        assert!(!is_valid_mime("text/pl ain"));
        assert!(!is_valid_mime("text/pla\nin"));
        assert!(!is_valid_mime("text/pla\u{0}in"));
        // Surrounding whitespace is fine — bare_mime trims it, matching how
        // every consumer normalizes before use.
        assert!(is_valid_mime(" text/plain\n"));
    }

    #[test]
    fn rejects_oversized() {
        let huge = format!("text/{}", "x".repeat(300));
        assert!(!is_valid_mime(&huge));
        // Parameters count toward the cap too.
        let huge_params = format!("text/plain;charset={}", "x".repeat(300));
        assert!(!is_valid_mime(&huge_params));
    }

    #[test]
    fn bare_mime_strips_params_trims_and_lowercases() {
        assert_eq!(bare_mime("text/plain;charset=utf-8"), "text/plain");
        assert_eq!(bare_mime("text/plain; charset=UTF-8"), "text/plain");
        assert_eq!(bare_mime("IMAGE/PNG"), "image/png");
        assert_eq!(bare_mime("text/html"), "text/html");
        assert_eq!(bare_mime("  text/uri-list  "), "text/uri-list");
    }
}
