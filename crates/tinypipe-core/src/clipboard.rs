//! OS clipboard bridge for the CDC-NCM relay.
//!
//! Forwards clipboard content generically: every native format the OS
//! clipboard offers is mapped to a canonical wire MIME via
//! [`crate::format_map`] (table hit, or passthrough for MIME-shaped names)
//! and announced; formats with no real MIME equivalent are dropped with a
//! debug log. Three flavors keep dedicated paths because clipboard-rs does
//! per-platform transcoding for them:
//!
//! - `text/plain[;charset=…]` → `get_text` / [`ClipboardContent::Text`]
//!   (UTF-16 → UTF-8 on Windows)
//! - `text/html`             → `get_html` / [`ClipboardContent::Html`]
//!   (CF_HTML preamble stripped/re-added on Windows)
//! - `text/uri-list`         → newline-joined file paths via
//!   [`ClipboardContent::Files`] (inbound apply only; local file paths are
//!   not forwarded outbound)
//!
//! Everything else — `image/png`, `image/jpeg`, `text/rtf`,
//! `application/pdf`, … — reads via `get_buffer(native)` and writes via
//! [`ClipboardContent::Other`] under the platform's preferred native name
//! (`public.png` on macOS, `"PNG"` on Windows, the MIME itself on X11).
//!
//! ## Two responsibilities
//!
//! 1. **Read** — [`ClipboardBridge::read_representations`] enumerates
//!    `available_formats()`, maps each native name to its wire MIME, and
//!    snapshots the mapped flavors into `(mime, bytes)` tuples.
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

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use clipboard_rs::{
    Clipboard, ClipboardContent, ClipboardContext, ClipboardHandler, ClipboardWatcher,
    ClipboardWatcherContext,
};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, trace, warn};

use tinypipe_protocol::{bare_mime, is_valid_mime};

use crate::format_map;
use crate::stream::MAX_INBOUND_MEM_BYTES;

/// Canonical wire spellings for the flavors with dedicated read/write
/// paths. The generic path announces whatever [`format_map`] maps to.
pub const MIME_TEXT_PLAIN: &str = "text/plain;charset=utf-8";
pub const MIME_TEXT_HTML: &str = "text/html";
pub const MIME_IMAGE_PNG: &str = "image/png";
pub const MIME_URI_LIST: &str = "text/uri-list";

/// Skip outbound flavors larger than this. Symmetric with the receiver's
/// in-memory cap — and since we read whole buffers, it also bounds host
/// RAM per flavor. Large-but-under-cap flavors stream fine on the wire.
const MAX_OUTBOUND_REP_BYTES: usize = MAX_INBOUND_MEM_BYTES;

/// Stop reading after this many flavors. Office-style clipboards expose
/// 20+ native formats; after mapping, survivors are few — this bounds the
/// pathological case (many distinct mapped MIMEs, each up to the size cap).
const MAX_OFFER_FLAVORS: usize = 16;

#[derive(Error, Debug)]
pub enum ClipboardError {
    #[error("clipboard-rs: {0}")]
    Backend(String),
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

    /// Snapshot the OS clipboard: enumerate the native formats on offer,
    /// map each to its canonical wire MIME, and read the mapped ones.
    /// Empty result means the clipboard contains no formats we forward.
    pub fn read_representations(&self) -> Result<Vec<Representation>, ClipboardError> {
        // Enumeration error ⇒ treat as empty — X11 errors on an empty
        // clipboard, and an unreadable clipboard has nothing to offer.
        let natives = self.ctx.available_formats().unwrap_or_default();

        let mut out: Vec<Representation> = Vec::new();
        // Several native names can map to one MIME (`UTF8_STRING` and the
        // `text/plain` atoms; modern + legacy pasteboard types). First
        // successful read wins, keyed by the bare MIME.
        let mut seen: HashSet<String> = HashSet::new();

        for native in &natives {
            if out.len() >= MAX_OFFER_FLAVORS {
                debug!(
                    total = natives.len(),
                    forwarded = out.len(),
                    "clipboard offers more flavors than we forward; truncating"
                );
                break;
            }
            let Some(mime) = format_map::wire_mime_for_native(native) else {
                debug!(format = %native, "no MIME mapping for native clipboard format; dropping");
                continue;
            };
            let bare = bare_mime(&mime);
            if seen.contains(&bare) {
                continue;
            }

            // text/plain and text/html keep dedicated reads — clipboard-rs
            // transcodes per platform (UTF-16 on Windows, CF_HTML preamble)
            // — and announce their canonical wire spelling regardless of
            // which native variant advertised them. Everything else reads
            // raw bytes BY NATIVE NAME (`public.png`, `"PNG"`, …), not by
            // MIME — pasteboards key on the native string.
            let rep = match bare.as_str() {
                "text/plain" => {
                    self.ctx
                        .get_text()
                        .ok()
                        .filter(|t| !t.is_empty())
                        .map(|t| Representation {
                            mime: MIME_TEXT_PLAIN.to_string(),
                            bytes: t.into_bytes(),
                        })
                }
                "text/html" => {
                    self.ctx
                        .get_html()
                        .ok()
                        .filter(|h| !h.is_empty())
                        .map(|h| Representation {
                            mime: MIME_TEXT_HTML.to_string(),
                            bytes: h.into_bytes(),
                        })
                }
                _ => self
                    .ctx
                    .get_buffer(native)
                    .ok()
                    .filter(|b| !b.is_empty())
                    .map(|bytes| Representation { mime, bytes }),
            };
            // Failed/empty read: leave `bare` unmarked so an alias native
            // for the same MIME still gets its chance.
            let Some(rep) = rep else { continue };
            if rep.bytes.len() > MAX_OUTBOUND_REP_BYTES {
                warn!(
                    mime = %rep.mime,
                    bytes = rep.bytes.len(),
                    "outbound flavor exceeds size cap; skipping"
                );
                seen.insert(bare);
                continue;
            }
            seen.insert(bare);
            out.push(rep);
        }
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
        let (contents, armed) = plan_contents(reps);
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

/// Map each flavor to a `ClipboardContent` for one atomic `set`, plus the
/// echo-suppression entries to arm — keyed by the *bare* MIME and recorded
/// ONLY for flavors that will actually land, so a later
/// `read_representations` (which keys the same way) matches our own write
/// and we never arm suppression for a flavor that was skipped.
///
/// Pure planning, no clipboard I/O — unit-testable without a windowing
/// session. The whole point is one `set` call carrying every flavor, so the
/// paste target picks the best one — rather than one `set` per flavor, each
/// clobbering the last.
fn plan_contents(reps: &[Representation]) -> (Vec<ClipboardContent>, Vec<(String, Vec<u8>)>) {
    let mut contents: Vec<ClipboardContent> = Vec::with_capacity(reps.len());
    let mut armed: Vec<(String, Vec<u8>)> = Vec::with_capacity(reps.len());
    for rep in reps {
        if !is_valid_mime(&rep.mime) {
            warn!(mime = %rep.mime, "skipping malformed MIME in apply_all");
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
            "text/uri-list" => match parse_uri_list(&rep.bytes) {
                Ok(files) if !files.is_empty() => contents.push(ClipboardContent::Files(files)),
                Ok(_) => continue,
                Err(e) => {
                    warn!(error = %e, "text/uri-list parse failed; skipping flavor");
                    continue;
                }
            },
            // Everything else writes raw bytes under the platform's
            // preferred native name (`public.png` on macOS, `"PNG"` on
            // Windows), falling back to the bare MIME itself — correct on
            // X11, a registered format on Windows, a verbatim pasteboard
            // type on macOS. Avoids clipboard-rs's heavy `image` feature.
            _ => {
                let native = format_map::native_for_wire_mime(&rep.mime)
                    .map(str::to_string)
                    .unwrap_or_else(|| bare.clone());
                trace!(mime = %rep.mime, native = %native, "writing flavor under native format name");
                contents.push(ClipboardContent::Other(native, rep.bytes.clone()));
            }
        }
        armed.push((bare, rep.bytes.clone()));
    }
    (contents, armed)
}

/// Parse a `text/uri-list` body into bare file paths: trim each line, drop
/// blanks and `#` comments, and strip a leading `file://` scheme.
fn parse_uri_list(bytes: &[u8]) -> Result<Vec<String>, ClipboardError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|e| ClipboardError::Backend(format!("text/uri-list not UTF-8: {e}")))?;
    Ok(s.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.strip_prefix("file://").unwrap_or(l).to_string())
        .collect())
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

    fn rep(mime: &str, bytes: &[u8]) -> Representation {
        Representation {
            mime: mime.to_string(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn plan_contents_dispatches_dedicated_arms() {
        let reps = [
            rep(MIME_TEXT_PLAIN, b"hello"),
            rep("TEXT/HTML", b"<b>hi</b>"),
            rep(MIME_URI_LIST, b"file:///tmp/a.txt\n"),
        ];
        let (contents, armed) = plan_contents(&reps);
        assert!(matches!(&contents[0], ClipboardContent::Text(s) if s == "hello"));
        assert!(matches!(&contents[1], ClipboardContent::Html(s) if s == "<b>hi</b>"));
        assert!(
            matches!(&contents[2], ClipboardContent::Files(f) if f == &["/tmp/a.txt".to_string()])
        );
        // Suppression armed per flavor, keyed by bare MIME.
        let keys: Vec<&str> = armed.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(keys, ["text/plain", "text/html", "text/uri-list"]);
    }

    #[test]
    fn plan_contents_generic_arm_uses_native_name() {
        let reps = [rep(MIME_IMAGE_PNG, b"\x89PNG"), rep("image/webp", b"RIFF")];
        let (contents, armed) = plan_contents(&reps);
        // image/png maps to the platform's preferred native name…
        let expected_png = crate::format_map::native_for_wire_mime("image/png")
            .unwrap_or("image/png")
            .to_string();
        assert!(
            matches!(&contents[0], ClipboardContent::Other(n, b) if *n == expected_png && b == b"\x89PNG")
        );
        // …and an unmapped-but-valid MIME falls back to its bare form.
        assert!(
            matches!(&contents[1], ClipboardContent::Other(n, b) if n == "image/webp" && b == b"RIFF")
        );
        assert_eq!(armed.len(), 2);
    }

    #[test]
    fn plan_contents_skips_malformed_without_arming() {
        let reps = [
            rep("not-a-mime", b"junk"),
            rep("web text/custom", b"junk"),
            rep(MIME_TEXT_PLAIN, b"ok"),
        ];
        let (contents, armed) = plan_contents(&reps);
        assert_eq!(contents.len(), 1);
        assert_eq!(armed.len(), 1);
        assert_eq!(armed[0].0, "text/plain");
    }

    #[test]
    fn plan_contents_skips_non_utf8_text_without_arming() {
        let reps = [rep(MIME_TEXT_PLAIN, &[0xff, 0xfe])];
        let (contents, armed) = plan_contents(&reps);
        assert!(contents.is_empty());
        assert!(armed.is_empty());
    }
}
