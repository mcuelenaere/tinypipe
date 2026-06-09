//! Web Async Clipboard API MIME allow-list.
//!
//! Senders MUST normalize each representation's `mime` to one of:
//!
//! - **Mandatory** — `text/plain` (with or without a `;charset=...` suffix),
//!   `text/html`, `image/png`.
//! - **Optional** — `text/uri-list`, `image/svg+xml`.
//! - **Custom** — anything prefixed with the literal `"web "` (the space is
//!   significant; the Web Clipboard API uses it for app-defined MIME types
//!   that browsers pass through unrestricted).
//!
//! Anything outside this set must be either re-encoded or dropped before
//! announcement. The check is the same on both sides of the wire so the
//! relay never sees a non-Clipboard-API MIME.

/// The bare MIME type with any parameter (`;charset=utf-8`, etc.) stripped,
/// surrounding whitespace trimmed, and the type lower-cased for
/// case-insensitive matching. The single normalization helper shared by the
/// allow-list here and the agent's compression/clipboard logic.
pub fn bare_mime(mime: &str) -> String {
    let core = match mime.find(';') {
        Some(i) => &mime[..i],
        None => mime,
    };
    core.trim().to_ascii_lowercase()
}

/// Returns `true` iff `mime` is acceptable per the Async Clipboard API rules.
///
/// The comparison is case-insensitive for the MIME type (HTTP / IANA convention)
/// but case-sensitive for the `"web "` prefix — the Web Clipboard API
/// specifically uses a lowercase literal there. Arbitrary parameters are
/// accepted as long as the bare type matches (e.g. `text/plain;charset=utf-8`).
pub fn is_async_clipboard_mime(mime: &str) -> bool {
    if mime.starts_with("web ") && mime.len() > "web ".len() {
        return true;
    }
    matches!(
        bare_mime(mime).as_str(),
        "text/plain" | "text/html" | "image/png" | "text/uri-list" | "image/svg+xml"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_mandatory_set() {
        assert!(is_async_clipboard_mime("text/plain"));
        assert!(is_async_clipboard_mime("text/plain;charset=utf-8"));
        assert!(is_async_clipboard_mime("text/plain; charset=utf-8"));
        assert!(is_async_clipboard_mime("text/html"));
        assert!(is_async_clipboard_mime("image/png"));
    }

    #[test]
    fn accepts_optional_set() {
        assert!(is_async_clipboard_mime("text/uri-list"));
        assert!(is_async_clipboard_mime("image/svg+xml"));
    }

    #[test]
    fn accepts_web_prefix() {
        assert!(is_async_clipboard_mime("web custom/x-foo"));
        assert!(is_async_clipboard_mime("web text/markdown"));
    }

    #[test]
    fn rejects_bare_web_prefix() {
        // Plain "web " with no remainder isn't a real MIME type.
        assert!(!is_async_clipboard_mime("web "));
    }

    #[test]
    fn rejects_other_types() {
        assert!(!is_async_clipboard_mime("application/json"));
        assert!(!is_async_clipboard_mime("image/jpeg"));
        assert!(!is_async_clipboard_mime("text/rtf"));
        assert!(!is_async_clipboard_mime(""));
    }

    #[test]
    fn case_insensitive_for_bare_type() {
        assert!(is_async_clipboard_mime("Text/Plain"));
        assert!(is_async_clipboard_mime("IMAGE/PNG"));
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
