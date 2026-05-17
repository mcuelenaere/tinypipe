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
//! 1. **Read** — [`ClipboardBridge::read_representations`] snapshots the
//!    current OS clipboard into `(mime, bytes)` tuples filtered to the
//!    [`tinypipe_protocol::is_async_clipboard_mime`] allow-list.
//! 2. **Write** — [`ClipboardBridge::apply`] writes one inbound
//!    representation onto the OS clipboard.
//!
//! ## Echo suppression
//!
//! When the agent applies an inbound representation, the OS clipboard fires
//! a change event through our own watcher. Re-broadcasting that would loop
//! forever. We suppress by stashing the last set of bytes-per-MIME we wrote
//! and short-circuiting any subsequent read that matches. The suppression
//! is sticky — it stays until the user copies something different — so
//! platforms that fire multiple change events per `set_*` are handled
//! gracefully.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use clipboard_rs::{
    Clipboard, ClipboardContent, ClipboardContext, ClipboardHandler, ClipboardWatcher,
    ClipboardWatcherContext, ContentFormat,
};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, trace, warn};

use tinypipe_protocol::is_async_clipboard_mime;

/// MIME literals we expect on the wire. Senders MUST use these exact
/// strings; receivers normalize them via [`is_async_clipboard_mime`].
pub const MIME_TEXT_PLAIN: &str = "text/plain;charset=utf-8";
pub const MIME_TEXT_HTML: &str = "text/html";
pub const MIME_IMAGE_PNG: &str = "image/png";
pub const MIME_URI_LIST: &str = "text/uri-list";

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

/// Echo-suppression state. Shared between the inbound `apply` calls and the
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

    /// Snapshot the OS clipboard into Async-Clipboard-API representations.
    /// Empty result means the clipboard contains no MIMEs we forward.
    pub fn read_representations(&self) -> Result<Vec<Representation>, ClipboardError> {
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

    /// Write one representation to the OS clipboard.
    pub fn apply(&self, rep: &Representation) -> Result<(), ClipboardError> {
        if !is_async_clipboard_mime(&rep.mime) {
            return Err(ClipboardError::UnsupportedMime(rep.mime.clone()));
        }
        let bare = bare_mime(&rep.mime);
        trace!(mime = %rep.mime, bytes = rep.bytes.len(), "applying inbound representation");

        // Stash for echo suppression BEFORE writing so the change event
        // raced by the OS clipboard always sees us already armed.
        self.suppression
            .lock()
            .unwrap()
            .insert(rep.mime.clone(), rep.bytes.clone());

        match bare.as_str() {
            "text/plain" => {
                let s = std::str::from_utf8(&rep.bytes)
                    .map_err(|e| ClipboardError::Backend(format!("text/plain not UTF-8: {e}")))?;
                self.ctx.set_text(s.to_string())?;
            }
            "text/html" => {
                let s = std::str::from_utf8(&rep.bytes)
                    .map_err(|e| ClipboardError::Backend(format!("text/html not UTF-8: {e}")))?;
                self.ctx.set_html(s.to_string())?;
            }
            "image/png" => {
                self.ctx.set_buffer("image/png", rep.bytes.clone())?;
            }
            "text/uri-list" => {
                let s = std::str::from_utf8(&rep.bytes).map_err(|e| {
                    ClipboardError::Backend(format!("text/uri-list not UTF-8: {e}"))
                })?;
                let files: Vec<String> = s
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(|l| l.strip_prefix("file://").unwrap_or(l).to_string())
                    .collect();
                if !files.is_empty() {
                    self.ctx
                        .set(vec![ClipboardContent::Files(files)])
                        .map_err(|e| ClipboardError::Backend(e.to_string()))?;
                }
            }
            other => {
                return Err(ClipboardError::UnsupportedMime(other.to_string()));
            }
        }
        Ok(())
    }

    /// Returns `true` if `(mime, bytes)` matches the last value we wrote
    /// via [`apply`]. Used by the watcher to drop echoes.
    pub fn is_suppressed(&self, mime: &str, bytes: &[u8]) -> bool {
        self.suppression
            .lock()
            .unwrap()
            .get(mime)
            .map(|v| v.as_slice() == bytes)
            .unwrap_or(false)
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

/// Strip optional MIME parameters (`;charset=utf-8`, etc.) and lower-case
/// the bare type for case-insensitive matching.
fn bare_mime(mime: &str) -> String {
    let core = match mime.find(';') {
        Some(i) => &mime[..i],
        None => mime,
    };
    core.trim().to_ascii_lowercase()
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

    #[test]
    fn bare_mime_strips_params_and_lowercases() {
        assert_eq!(bare_mime("text/plain;charset=utf-8"), "text/plain");
        assert_eq!(bare_mime("text/plain; charset=UTF-8"), "text/plain");
        assert_eq!(bare_mime("IMAGE/PNG"), "image/png");
        assert_eq!(bare_mime("text/html"), "text/html");
    }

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
}
