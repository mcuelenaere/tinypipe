//! Native clipboard format name ↔ canonical wire MIME mapping.
//!
//! The wire carries real, canonical MIME types verbatim (see
//! `tinypipe-protocol/docs/mime.md`). Each platform's clipboard names its
//! formats differently, though:
//!
//! - **X11** atoms mostly *are* MIME strings (`image/png`), plus a few
//!   legacy text atoms (`UTF8_STRING`).
//! - **macOS** NSPasteboard types are UTIs (`public.png`, `public.rtf`).
//! - **Windows** uses registered format names (`"PNG"`, `"HTML Format"`,
//!   `"Rich Text Format"`) and `CF_*` constants for the standard set.
//!
//! [`wire_mime_for_native`] maps a native name to its canonical wire MIME:
//! a per-platform table hit wins; otherwise a MIME-shaped name (contains
//! `/`) passes through normalized, minus a denylist of app-private
//! pseudo-MIMEs; everything else is `None` (callers drop with a debug log).
//! [`native_for_wire_mime`] is the reverse — the preferred native name to
//! write a wire MIME under; `None` means "use the bare MIME itself".
//!
//! The tables for all three platforms are compiled unconditionally so the
//! mapping logic is unit-testable on any host; only the two public
//! functions select the active table via `cfg`.

use tinypipe_protocol::{bare_mime, is_valid_mime};

/// `(native format name, canonical wire MIME)` rows. Within a table, the
/// FIRST row carrying a given wire MIME is the preferred native name for
/// the reverse (write) direction — order rows accordingly.
type Table = &'static [(&'static str, &'static str)];

// NSPasteboard types: modern UTIs first (preferred for writes), then the
// legacy pre-UTI names some older apps still declare. `dyn.*` UTIs,
// `public.file-url`, webarchive etc. fall through to None (no `/`).
#[allow(dead_code)] // referenced on its own platform and in tests
static MACOS_TABLE: Table = &[
    ("public.utf8-plain-text", "text/plain;charset=utf-8"),
    ("public.html", "text/html"),
    ("public.png", "image/png"),
    ("public.jpeg", "image/jpeg"),
    ("public.tiff", "image/tiff"),
    ("com.compuserve.gif", "image/gif"),
    ("public.svg-image", "image/svg+xml"),
    ("public.rtf", "text/rtf"),
    ("com.adobe.pdf", "application/pdf"),
    ("Apple HTML pasteboard type", "text/html"),
    ("Apple PNG pasteboard type", "image/png"),
    ("NeXT TIFF v4.0 pasteboard type", "image/tiff"),
    ("NeXT Rich Text Format v1.0 pasteboard type", "text/rtf"),
];

// Registered format names as `available_formats()` reports them, plus the
// `CF_*` spelling clipboard-win gives the standard formats. CF_DIB /
// CF_DIBV5 / CF_BITMAP are deliberately absent: clipboard-rs `get_buffer`
// can only reach *registered named* formats, so the standard bitmap
// formats are unreachable without `get_image` (documented follow-up).
#[allow(dead_code)] // referenced on its own platform and in tests
static WINDOWS_TABLE: Table = &[
    ("CF_UNICODETEXT", "text/plain;charset=utf-8"),
    ("HTML Format", "text/html"),
    ("PNG", "image/png"),
    ("JFIF", "image/jpeg"),
    ("GIF", "image/gif"),
    ("TIFF", "image/tiff"),
    ("Rich Text Format", "text/rtf"),
    ("PDF", "application/pdf"),
];

// X11 atom names. Most targets are already MIME strings and ride the
// passthrough rule; these rows canonicalize the text aliases. The
// MIME-shaped spellings come first so the reverse direction prefers them
// over `UTF8_STRING`. `STRING`/`TEXT`/`COMPOUND_TEXT` (Latin-1 era) are
// deliberately absent — clipboards offering only those yield nothing via
// `get_text` today either. clipboard-rs already filters the protocol
// noise targets (TARGETS, TIMESTAMP, MULTIPLE, SAVE_TARGETS).
#[allow(dead_code)] // referenced on its own platform and in tests
static X11_TABLE: Table = &[
    ("text/plain;charset=utf-8", "text/plain;charset=utf-8"),
    ("text/plain;charset=UTF-8", "text/plain;charset=utf-8"),
    ("text/plain", "text/plain;charset=utf-8"),
    ("UTF8_STRING", "text/plain;charset=utf-8"),
    ("text/html", "text/html"),
    ("text/rtf", "text/rtf"),
    ("text/richtext", "text/rtf"),
];

/// App-private pseudo-MIMEs that are MIME-shaped but meaningless across
/// machines — matched against the bare type after normalization.
static DENIED_PASSTHROUGH_PREFIXES: &[&str] = &[
    "x-special/",
    "application/x-moz-",
    "text/_moz",
    "application/x-kde",
    "application/x-qt-",
    "chromium/",
];

/// Exact bare types excluded from passthrough. `text/uri-list` carries
/// local file paths that mean nothing on the far end; outbound file
/// forwarding is out of scope (the inbound apply path keeps its arm).
static DENIED_PASSTHROUGH_EXACT: &[&str] = &["text/uri-list"];

#[cfg(target_os = "macos")]
fn active_table() -> Table {
    MACOS_TABLE
}
#[cfg(target_os = "windows")]
fn active_table() -> Table {
    WINDOWS_TABLE
}
#[cfg(all(unix, not(target_os = "macos")))]
fn active_table() -> Table {
    X11_TABLE
}

/// Canonical wire MIME for a native clipboard format name, or `None` if
/// the format shouldn't be forwarded (callers drop it with a debug log).
pub fn wire_mime_for_native(native: &str) -> Option<String> {
    map_native(active_table(), native)
}

/// Preferred native format name to write a wire MIME under. `None` means
/// no table preference — write under the bare MIME string itself (correct
/// on X11, a registered format on Windows, a verbatim type on macOS).
pub fn native_for_wire_mime(mime: &str) -> Option<&'static str> {
    reverse(active_table(), mime)
}

fn map_native(table: Table, native: &str) -> Option<String> {
    if let Some((_, mime)) = table.iter().find(|(n, _)| *n == native) {
        return Some((*mime).to_string());
    }
    // Passthrough: native names that are already MIME-shaped (X11 atoms,
    // apps registering MIME strings on Windows/macOS) survive normalized.
    if !native.contains('/') {
        return None;
    }
    let normalized = native.trim().to_ascii_lowercase();
    if !is_valid_mime(&normalized) {
        return None;
    }
    let bare = bare_mime(&normalized);
    if DENIED_PASSTHROUGH_EXACT.contains(&bare.as_str())
        || DENIED_PASSTHROUGH_PREFIXES
            .iter()
            .any(|p| bare.starts_with(p))
    {
        return None;
    }
    Some(normalized)
}

fn reverse(table: Table, mime: &str) -> Option<&'static str> {
    let bare = bare_mime(mime);
    table
        .iter()
        .find(|(_, m)| bare_mime(m) == bare)
        .map(|(n, _)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_table_hits() {
        assert_eq!(
            map_native(MACOS_TABLE, "public.utf8-plain-text").as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            map_native(MACOS_TABLE, "public.png").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            map_native(MACOS_TABLE, "public.jpeg").as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            map_native(MACOS_TABLE, "com.adobe.pdf").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(
            map_native(MACOS_TABLE, "Apple PNG pasteboard type").as_deref(),
            Some("image/png")
        );
    }

    #[test]
    fn windows_table_hits() {
        assert_eq!(
            map_native(WINDOWS_TABLE, "CF_UNICODETEXT").as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            map_native(WINDOWS_TABLE, "HTML Format").as_deref(),
            Some("text/html")
        );
        assert_eq!(
            map_native(WINDOWS_TABLE, "PNG").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            map_native(WINDOWS_TABLE, "JFIF").as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            map_native(WINDOWS_TABLE, "Rich Text Format").as_deref(),
            Some("text/rtf")
        );
    }

    #[test]
    fn x11_table_hits() {
        assert_eq!(
            map_native(X11_TABLE, "UTF8_STRING").as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            map_native(X11_TABLE, "text/plain;charset=UTF-8").as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            map_native(X11_TABLE, "text/richtext").as_deref(),
            Some("text/rtf")
        );
    }

    #[test]
    fn mime_shaped_natives_pass_through_normalized() {
        assert_eq!(
            map_native(X11_TABLE, "image/png").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            map_native(X11_TABLE, "image/webp").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            map_native(X11_TABLE, "Image/WebP").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            map_native(X11_TABLE, "application/pdf").as_deref(),
            Some("application/pdf")
        );
        // Works against any table — apps register MIME strings on Windows too.
        assert_eq!(
            map_native(WINDOWS_TABLE, "image/svg+xml").as_deref(),
            Some("image/svg+xml")
        );
    }

    #[test]
    fn app_private_pseudo_mimes_are_denied() {
        assert_eq!(map_native(X11_TABLE, "x-special/gnome-copied-files"), None);
        assert_eq!(
            map_native(X11_TABLE, "application/x-moz-html-context"),
            None
        );
        assert_eq!(map_native(X11_TABLE, "text/_moz_htmlinfo"), None);
        assert_eq!(
            map_native(X11_TABLE, "application/x-kde-cutselection"),
            None
        );
        assert_eq!(map_native(X11_TABLE, "chromium/x-web-custom-data"), None);
        assert_eq!(map_native(X11_TABLE, "text/uri-list"), None);
    }

    #[test]
    fn non_mime_natives_drop() {
        assert_eq!(map_native(MACOS_TABLE, "dyn.abc123"), None);
        assert_eq!(map_native(MACOS_TABLE, "public.file-url"), None);
        assert_eq!(map_native(MACOS_TABLE, "com.apple.webarchive"), None);
        assert_eq!(map_native(WINDOWS_TABLE, "CF_DIB"), None);
        assert_eq!(map_native(WINDOWS_TABLE, "Ole Private Data"), None);
        assert_eq!(map_native(WINDOWS_TABLE, "unknown format"), None);
        assert_eq!(map_native(X11_TABLE, "STRING"), None);
        assert_eq!(map_native(X11_TABLE, "COMPOUND_TEXT"), None);
    }

    #[test]
    fn reverse_prefers_first_row_and_keys_on_bare() {
        assert_eq!(reverse(MACOS_TABLE, "image/png"), Some("public.png"));
        assert_eq!(reverse(MACOS_TABLE, "text/rtf"), Some("public.rtf"));
        assert_eq!(reverse(WINDOWS_TABLE, "image/png"), Some("PNG"));
        assert_eq!(
            reverse(WINDOWS_TABLE, "image/jpeg;quality=85"),
            Some("JFIF")
        );
        // X11 prefers the MIME-shaped spelling over UTF8_STRING.
        assert_eq!(
            reverse(X11_TABLE, "text/plain"),
            Some("text/plain;charset=utf-8")
        );
    }

    #[test]
    fn reverse_none_for_unmapped_mimes() {
        assert_eq!(reverse(MACOS_TABLE, "image/webp"), None);
        assert_eq!(reverse(WINDOWS_TABLE, "application/json"), None);
        assert_eq!(reverse(X11_TABLE, "image/png"), None);
    }
}
