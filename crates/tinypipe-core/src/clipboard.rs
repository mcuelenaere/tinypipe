//! OS clipboard bridge for the CDC-NCM relay.
//!
//! Replaces the v1-HID text-only bridge with one that handles the W3C Async
//! Clipboard API mandatory + optional set:
//!
//! - `text/plain[;charset=…]` → [`ClipboardContent::Text`]
//! - `text/html`             → [`ClipboardContent::Html`]
//! - `image/png`             → raw bytes via `get_buffer / set_buffer`
//! - `text/uri-list`         → newline-joined file paths via
//!   [`ClipboardContent::Files`] (the relay's request semantics line up
//!   with the Web Clipboard API).
//! - `image/svg+xml`         → raw bytes via `get_buffer / set_buffer` if
//!   the underlying clipboard-rs target exposes it.
//!
//! ## Two responsibilities
//!
//! 1. **Read** — [`ClipboardBridge::read_snapshot`] snapshots the current OS
//!    clipboard into [`LocalFlavor`]s: content forms (filtered to the
//!    [`tinypipe_protocol::is_async_clipboard_mime`] allow-list) carry their
//!    bytes, while copied *files* are carried by path and streamed from disk
//!    on demand — so copying a multi-gigabyte file costs no memory.
//! 2. **Write** — [`ClipboardSink::apply_all`] writes *all* flavors of one
//!    clipboard item onto the OS clipboard in a single atomic `set`, so the
//!    paste target can choose the best representation. The planner
//!    ([`crate::clip::ClipDriver`]) collects a clipboard item's inline +
//!    streamed reps and calls `apply_all` exactly once per item — never
//!    flavor-by-flavor, which would collapse a multi-flavor item to whichever
//!    write landed last.
//!
//! ## Echo suppression
//!
//! When the agent applies inbound representations, the OS clipboard fires a
//! change event through our own watcher. Re-broadcasting that would loop
//! forever. We suppress by stashing every flavor's bytes-per-MIME we wrote
//! and short-circuiting any subsequent read that matches. The suppression
//! is sticky — it stays until the user copies something different — so
//! platforms that fire multiple change events per `set` are handled
//! gracefully.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use clipboard_rs::{
    Clipboard, ClipboardContent, ClipboardContext, ClipboardHandler, ClipboardWatcher,
    ClipboardWatcherContext, ContentFormat,
};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, trace, warn};

use tinypipe_protocol::{bare_mime, is_async_clipboard_mime};

/// MIME literals we expect on the wire. Senders MUST use these exact
/// strings; receivers normalize them via [`is_async_clipboard_mime`].
pub const MIME_TEXT_PLAIN: &str = "text/plain;charset=utf-8";
pub const MIME_TEXT_HTML: &str = "text/html";
pub const MIME_IMAGE_PNG: &str = "image/png";
pub const MIME_URI_LIST: &str = "text/uri-list";
/// Fallback MIME for a file whose extension we don't recognize.
pub const MIME_OCTET_STREAM: &str = "application/octet-stream";

#[derive(Error, Debug)]
pub enum ClipboardError {
    #[error("clipboard-rs: {0}")]
    Backend(String),
    #[error("unsupported clipboard MIME: {0}")]
    UnsupportedMime(String),
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ClipboardError {
    fn from(e: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Backend(e.to_string())
    }
}

/// One representation in a clipboard offer or response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Representation {
    /// IANA MIME literal (e.g. `"text/plain;charset=utf-8"`).
    pub mime: String,
    /// Uncompressed bytes. Compression happens at the wire layer.
    pub bytes: Vec<u8>,
}

/// One flavor of a local clipboard snapshot.
///
/// Content forms carry their bytes; a copied file carries only its path, so the
/// planner can announce it by name + size and let the streaming layer read it
/// from disk when the peer actually pulls it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalFlavor {
    Content(Representation),
    File(PathBuf),
}

/// The write half of the OS clipboard, as the planner sees it. Keeping it a
/// trait lets [`crate::clip::ClipDriver`] be unit-tested with an in-memory
/// fake that records the `apply_all` calls — the real [`ClipboardBridge`]
/// needs a windowing-system session that CI doesn't have.
pub trait ClipboardSink: Send + Sync {
    /// Apply *all* flavors of one clipboard item in a single atomic write.
    /// Echo suppression MUST be armed for every flavor before the write lands.
    fn apply_all(&self, reps: &[Representation]) -> Result<(), ClipboardError>;

    /// Returns `true` if `(mime, bytes)` matches a flavor we last wrote via
    /// [`apply_all`]. The watcher uses this to drop echoes of our own writes.
    fn is_suppressed(&self, mime: &str, bytes: &[u8]) -> bool;
}

/// Echo-suppression state. Shared between the inbound `apply_all` call and the
/// outbound watcher so we don't re-broadcast our own writes.
type SuppressionState = Arc<Mutex<HashMap<String, Vec<u8>>>>;

pub struct ClipboardBridge {
    ctx: ClipboardContext,
    suppression: SuppressionState,
}

impl ClipboardBridge {
    pub fn new() -> Result<Self, ClipboardError> {
        Ok(Self {
            ctx: ClipboardContext::new()?,
            suppression: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Snapshot the OS clipboard. Empty result means it holds nothing we
    /// forward.
    ///
    /// A file copy wins outright: when the clipboard carries file references,
    /// the files *are* the content, and the text flavor the OS pairs with them
    /// is just a listing of local paths — meaningless on the peer's filesystem
    /// and a needless disclosure of our directory layout. So a file snapshot
    /// carries only [`LocalFlavor::File`]s.
    pub fn read_snapshot(&self) -> Result<Vec<LocalFlavor>, ClipboardError> {
        if self.ctx.has(ContentFormat::Files) {
            match self.ctx.get_files() {
                Ok(uris) => {
                    let files: Vec<LocalFlavor> = uris
                        .iter()
                        .map(|u| LocalFlavor::File(path_from_uri(u)))
                        .collect();
                    if !files.is_empty() {
                        trace!(files = files.len(), "clipboard holds file references");
                        return Ok(files);
                    }
                }
                Err(e) => warn!(error = %e, "clipboard claimed files but get_files failed"),
            }
        }
        Ok(self
            .read_content()?
            .into_iter()
            .map(LocalFlavor::Content)
            .collect())
    }

    /// The in-memory flavors of the current clipboard, filtered to the
    /// Async-Clipboard-API allow-list.
    fn read_content(&self) -> Result<Vec<Representation>, ClipboardError> {
        let mut out = Vec::new();

        // text/plain — always try first; the OS clipboard almost always has
        // some text equivalent for non-binary content.
        if let Ok(text) = self.ctx.get_text() {
            if !text.is_empty() {
                out.push(Representation {
                    mime: MIME_TEXT_PLAIN.to_string(),
                    bytes: text.into_bytes(),
                });
            }
        }

        // text/html — only if there's an HTML representation distinct from
        // the text/plain we already grabbed.
        if self.ctx.has(ContentFormat::Html) {
            if let Ok(html) = self.ctx.get_html() {
                if !html.is_empty() {
                    out.push(Representation {
                        mime: MIME_TEXT_HTML.to_string(),
                        bytes: html.into_bytes(),
                    });
                }
            }
        }

        // image/png — pull raw bytes via get_buffer to avoid needing the
        // clipboard-rs `image` feature (which would pull in the heavy
        // `image` crate).
        let png_buf = self.ctx.get_buffer("image/png");
        if let Ok(bytes) = png_buf {
            if !bytes.is_empty() {
                out.push(Representation {
                    mime: MIME_IMAGE_PNG.to_string(),
                    bytes,
                });
            }
        }

        // Filter to the allow-list as a final safety net.
        out.retain(|r| is_async_clipboard_mime(&r.mime));
        Ok(out)
    }

    /// Spawn the OS clipboard watcher thread. Each change ticks `notify`.
    /// The driver reads the clipboard state via [`read_representations`]
    /// after each tick — keeping the watcher itself lean.
    pub fn spawn_watcher(
        &self,
        notify: UnboundedSender<()>,
    ) -> Result<WatcherHandle, ClipboardError> {
        let mut watcher = ClipboardWatcherContext::new()?;
        let handler = Handler { notify };
        let shutdown = watcher.add_handler(handler).get_shutdown_channel();

        let join = std::thread::Builder::new()
            .name("tinypipe-clipboard-watch".into())
            .spawn(move || {
                watcher.start_watch();
            })
            .map_err(|e| ClipboardError::Backend(format!("spawn watcher thread: {e}")))?;

        Ok(WatcherHandle { join, shutdown })
    }
}

impl ClipboardSink for ClipboardBridge {
    fn apply_all(&self, reps: &[Representation]) -> Result<(), ClipboardError> {
        // Map each flavor to a `ClipboardContent`. The whole point is one `set`
        // call carrying every flavor, so the paste target picks the best one —
        // rather than one `set` per flavor, each clobbering the last. Alongside,
        // collect the echo-suppression entries — keyed by the *bare* MIME and
        // recorded ONLY for flavors we actually write — so a later
        // `read_representations` (which keys by the canonical MIME constants)
        // matches and we don't re-broadcast our own write, and we never arm
        // suppression for a flavor that never landed.
        let mut contents: Vec<ClipboardContent> = Vec::with_capacity(reps.len());
        let mut armed: Vec<(String, Vec<u8>)> = Vec::with_capacity(reps.len());
        for rep in reps {
            if !is_async_clipboard_mime(&rep.mime) {
                warn!(mime = %rep.mime, "skipping non-async-clipboard MIME in apply_all");
                continue;
            }
            let bare = bare_mime(&rep.mime);
            match bare.as_str() {
                "text/plain" => match std::str::from_utf8(&rep.bytes) {
                    Ok(s) => contents.push(ClipboardContent::Text(s.to_string())),
                    Err(e) => {
                        warn!(error = %e, "text/plain not UTF-8; skipping flavor");
                        continue;
                    }
                },
                "text/html" => match std::str::from_utf8(&rep.bytes) {
                    Ok(s) => contents.push(ClipboardContent::Html(s.to_string())),
                    Err(e) => {
                        warn!(error = %e, "text/html not UTF-8; skipping flavor");
                        continue;
                    }
                },
                // Raw PNG bytes via the `Other` format — identical to the
                // `set_buffer("image/png", …)` the single-flavor path used, but
                // composable into the one combined `set` call. Avoids needing
                // clipboard-rs's heavy `image` feature.
                "image/png" => {
                    contents.push(ClipboardContent::Other(
                        "image/png".to_string(),
                        rep.bytes.clone(),
                    ));
                }
                "text/uri-list" => match parse_uri_list(&rep.bytes) {
                    Ok(files) if !files.is_empty() => contents.push(ClipboardContent::Files(files)),
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "text/uri-list parse failed; skipping flavor");
                        continue;
                    }
                },
                other => {
                    warn!(mime = %other, "unsupported clipboard MIME in apply_all; skipping flavor");
                    continue;
                }
            }
            armed.push((bare, rep.bytes.clone()));
        }

        if contents.is_empty() {
            return Ok(());
        }

        // Arm suppression BEFORE the write, so a change event the OS races
        // against our `set` always finds us already armed for every flavor.
        {
            let mut sup = self.suppression.lock().unwrap();
            for (mime, bytes) in armed {
                sup.insert(mime, bytes);
            }
        }
        trace!(
            flavors = contents.len(),
            "applying clipboard item atomically"
        );
        self.ctx
            .set(contents)
            .map_err(|e| ClipboardError::Backend(e.to_string()))?;
        Ok(())
    }

    fn is_suppressed(&self, mime: &str, bytes: &[u8]) -> bool {
        // Normalize the lookup key the same way `apply_all` normalizes the
        // arming key, so a non-canonical inbound MIME (bare `text/plain`,
        // different charset case, …) can't slip past suppression.
        self.suppression
            .lock()
            .unwrap()
            .get(&bare_mime(mime))
            .map(|v| v.as_slice() == bytes)
            .unwrap_or(false)
    }
}

/// Whether [`ClipboardSink::apply_all`] can actually render this MIME onto the
/// OS clipboard — a strict subset of [`is_async_clipboard_mime`] (which also
/// admits `image/svg+xml` and `web *` custom types we have no write path for).
/// The planner gates on this so it only collects, and only pulls streams for,
/// flavors it can apply — never stranding an item waiting on (or wasting a
/// stream on) a flavor `apply_all` would silently skip.
pub(crate) fn is_applicable_mime(mime: &str) -> bool {
    matches!(
        bare_mime(mime).as_str(),
        "text/plain" | "text/html" | "image/png" | "text/uri-list"
    )
}

/// Parse a `text/uri-list` body into bare file paths: trim each line, drop
/// blanks and `#` comments, and turn each entry into a local path.
pub(crate) fn parse_uri_list(bytes: &[u8]) -> Result<Vec<String>, ClipboardError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|e| ClipboardError::Backend(format!("text/uri-list not UTF-8: {e}")))?;
    Ok(s.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| path_from_uri(l).to_string_lossy().into_owned())
        .collect())
}

/// A `file://` URI (or a bare path) as a local path.
///
/// The leading slash in `file:///C:/dir/x` belongs to the URI, not the path, so
/// it is dropped when what follows looks like a Windows drive — otherwise the
/// result (`/C:/dir/x`) names nothing.
fn path_from_uri(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    // `file://host/share` (UNC) keeps its authority; only the empty-authority
    // form reaches here with a leading slash.
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' && bytes[1].is_ascii_alphabetic() {
        return PathBuf::from(&rest[1..]);
    }
    PathBuf::from(rest)
}

/// Render local paths as a `text/uri-list` body, the form
/// [`ClipboardSink::apply_all`] turns back into OS file references.
pub fn uri_list_for_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        // A Windows path (`C:\dir\x`) needs the URI's leading slash and forward
        // separators; a POSIX path is already URI-shaped.
        let s = p.to_string_lossy().replace('\\', "/");
        if !s.starts_with('/') {
            out.push('/');
        }
        out.push_str(&s);
        out.push('\n');
    }
    out.into_bytes()
}

/// Best-effort MIME for a file name, by extension.
///
/// Only used to pick a compression codec and to label the representation, so an
/// unknown extension falling back to `application/octet-stream` costs nothing
/// but a missed compression opportunity.
pub fn mime_for_file_name(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "log" | "md" | "csv" | "ini" | "cfg" | "conf" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "bz2" => "application/x-bzip2",
        "xz" => "application/x-xz",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "zst" => "application/zstd",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => MIME_OCTET_STREAM,
    }
}

/// Handle returned by [`ClipboardBridge::spawn_watcher`]. Call [`stop`] to
/// signal the watcher thread to exit and join.
pub struct WatcherHandle {
    join: JoinHandle<()>,
    shutdown: clipboard_rs::WatcherShutdown,
}

impl WatcherHandle {
    pub fn stop(self) {
        self.shutdown.stop();
        let _ = self.join.join();
    }
}

struct Handler {
    notify: UnboundedSender<()>,
}

impl ClipboardHandler for Handler {
    fn on_clipboard_change(&mut self) {
        // The driver reads the actual state; we just signal there's a
        // change to look at. `try_send`-style: if the channel is closed or
        // full (UnboundedSender doesn't backpressure but we still match the
        // disconnected case), the driver has already shut down.
        if self.notify.send(()).is_err() {
            debug!("clipboard watcher: notify channel closed; future events will be dropped");
            // Note: ClipboardHandler is `&mut self` but offers no way to
            // signal "please stop calling me". We rely on the WatcherHandle
            // shutdown channel being driven from the outside instead.
            warn!("clipboard change after driver shutdown — orphan watcher thread will exit on next stop()");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // We deliberately don't test against the real OS clipboard here —
    // clipboard-rs's ClipboardContext::new() depends on a windowing-system
    // session that CI doesn't provide. Integration is covered at smoke-test
    // time against a real desktop session.

    #[test]
    fn representation_struct_is_value() {
        let r = Representation {
            mime: MIME_TEXT_PLAIN.to_string(),
            bytes: b"hello".to_vec(),
        };
        let cloned = r.clone();
        assert_eq!(r, cloned);
    }

    /// The `text/uri-list` we hand the OS must survive being parsed back, on
    /// every platform. A Windows URI carries a leading slash before the drive
    /// (`file:///C:/…`) that is part of the URI, not the path — stripping only
    /// the scheme leaves `/C:/…`, which names nothing. Pure string logic, so
    /// this runs (and would have caught that) on any host.
    #[test]
    fn uri_list_round_trips_posix_and_windows_paths() {
        let posix = vec![PathBuf::from("/tmp/a.txt")];
        let body = uri_list_for_paths(&posix);
        assert_eq!(
            String::from_utf8(body.clone()).unwrap(),
            "file:///tmp/a.txt\n"
        );
        assert_eq!(
            parse_uri_list(&body).unwrap(),
            vec!["/tmp/a.txt".to_string()]
        );

        // A Windows path picks up the URI's leading slash and forward
        // separators on the way out, and loses them again on the way back.
        let windows = vec![PathBuf::from(r"C:\dir\x.txt")];
        let body = uri_list_for_paths(&windows);
        assert_eq!(
            String::from_utf8(body.clone()).unwrap(),
            "file:///C:/dir/x.txt\n"
        );
        assert_eq!(
            parse_uri_list(&body).unwrap(),
            vec!["C:/dir/x.txt".to_string()]
        );

        // The drive-letter rule must not eat a leading slash from a real path.
        assert_eq!(
            path_from_uri("file:///etc/hosts"),
            PathBuf::from("/etc/hosts")
        );
        assert_eq!(path_from_uri("/bare/path"), PathBuf::from("/bare/path"));
    }

    #[test]
    fn applicable_mime_is_what_apply_all_can_write() {
        // The four flavors `apply_all` has arms for — params/case-insensitive.
        for m in [
            "text/plain",
            "text/plain;charset=utf-8",
            "TEXT/HTML",
            "image/png",
            "text/uri-list",
        ] {
            assert!(is_applicable_mime(m), "{m} should be applicable");
        }
        // On the wire allow-list but with no `apply_all` arm — must NOT be
        // collected, else the item strands or emits an empty write.
        for m in ["image/svg+xml", "web text/custom", "application/json"] {
            assert!(!is_applicable_mime(m), "{m} must not be applicable");
        }
    }
}
