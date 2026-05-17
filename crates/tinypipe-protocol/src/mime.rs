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

/// Returns `true` iff `mime` is acceptable per the Async Clipboard API rules.
///
/// The comparison is case-insensitive for the MIME type (HTTP / IANA convention)
/// but case-sensitive for the `"web "` prefix — the Web Clipboard API
/// specifically uses a lowercase literal there.
pub fn is_async_clipboard_mime(mime: &str) -> bool {
    if mime.starts_with("web ") && mime.len() > "web ".len() {
        return true;
    }

    // Split off any parameter (`; charset=utf-8`, etc.). We accept arbitrary
    // parameters as long as the bare type matches.
    let (bare, params) = match mime.find(';') {
        Some(i) => (mime[..i].trim_end(), Some(mime[i..].trim_start())),
        None => (mime.trim_end(), None),
    };
    let bare = bare.to_ascii_lowercase();

    let bare_ok = matches!(
        bare.as_str(),
        "text/plain" | "text/html" | "image/png" | "text/uri-list" | "image/svg+xml"
    );
    if !bare_ok {
        return false;
    }
    // Allow `text/plain` to carry a `charset=` parameter (the JetKVM web UI
    // always normalizes to `text/plain;charset=utf-8`); other parameters
    // pass through without inspection. The relay does not interpret them.
    let _ = params;
    true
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
}
