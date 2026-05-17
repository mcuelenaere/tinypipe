//! OS clipboard bridge.
//!
//! Two responsibilities:
//!
//! 1. **Inbound** — when the runtime delivers a `ClipboardWrite` from JetKVM,
//!    [`ClipboardBridge::apply`] writes its `text/plain;charset=utf-8`
//!    representation onto the OS clipboard.
//! 2. **Outbound** — [`ClipboardBridge::spawn_watcher`] runs a `clipboard-rs`
//!    change listener on a worker thread; each local copy is encoded as a
//!    single-representation `ClipboardWrite` and pushed into a channel for
//!    [`crate::runtime::run_blocking`] to seal and send.
//!
//! ### Echo suppression
//!
//! When we [`apply`] inbound text, the OS clipboard fires a change event
//! through our own watcher. Forwarding that back as an outbound message would
//! create an infinite loop. We suppress it by remembering the last text we
//! applied and short-circuiting any matching change event. The suppression is
//! sticky — it stays until the user copies something different — which also
//! gracefully handles platforms that fire the event multiple times per
//! `set_text`.
//!
//! v1 is text-only (matches HID_PROTOCOL.md §1: only `mime_id = 0x01` is
//! required). Non-text representations on either side are dropped with a log.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use clipboard_rs::{
    Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
};
use crossbeam_channel::{Sender, TrySendError};
use thiserror::Error;
use tracing::{debug, trace, warn};

use tinypipe_protocol::{
    compression::Encoding,
    message::{ClipboardWrite, MimeId, Representation},
};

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

/// Holds an OS clipboard handle for the **inbound** direction (the runtime's
/// thread calls `apply` here), plus the suppression state shared with the
/// watcher thread.
pub struct ClipboardBridge {
    ctx: ClipboardContext,
    suppression: Arc<Mutex<Option<String>>>,
}

impl ClipboardBridge {
    pub fn new() -> Result<Self, ClipboardError> {
        Ok(Self {
            ctx: ClipboardContext::new()?,
            suppression: Arc::new(Mutex::new(None)),
        })
    }

    /// Write the `text/plain;charset=utf-8` representation of `cw` onto the OS
    /// clipboard. No-op if `cw` has no recognizable text representation.
    pub fn apply(&self, cw: &ClipboardWrite) -> Result<(), ClipboardError> {
        match extract_text(cw) {
            Some(text) => {
                trace!(bytes = text.len(), "applying inbound CLIPBOARD_WRITE");
                *self.suppression.lock().unwrap() = Some(text.clone());
                self.ctx.set_text(text)?;
                Ok(())
            }
            None => {
                debug!(
                    formats = cw.formats.len(),
                    "inbound CLIPBOARD_WRITE has no usable text/plain;charset=utf-8 representation; ignoring"
                );
                Ok(())
            }
        }
    }

    /// Spawn a background thread that watches the OS clipboard for changes.
    /// Each external copy is sent as a `ClipboardWrite` to `outbound_tx`.
    ///
    /// The returned join handle owns the watcher thread; dropping it does NOT
    /// stop the watcher — use `shutdown.stop()` on the returned handle to
    /// signal exit.
    pub fn spawn_watcher(
        &self,
        outbound_tx: Sender<ClipboardWrite>,
    ) -> Result<WatcherHandle, ClipboardError> {
        let suppression = self.suppression.clone();

        // The watcher needs its own ClipboardContext (the watcher thread does
        // the reading); ClipboardContext isn't Send/Sync, so we can't share.
        let mut watcher = ClipboardWatcherContext::new()?;
        let handler = Handler {
            ctx: ClipboardContext::new()?,
            suppression,
            outbound_tx,
        };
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

/// Handle returned by [`ClipboardBridge::spawn_watcher`]. Call [`stop`] to
/// signal the watcher thread to exit, then join.
pub struct WatcherHandle {
    join: JoinHandle<()>,
    shutdown: clipboard_rs::WatcherShutdown,
}

impl WatcherHandle {
    /// Signal the watcher to exit and join its thread.
    pub fn stop(self) {
        self.shutdown.stop();
        let _ = self.join.join();
    }
}

struct Handler {
    ctx: ClipboardContext,
    suppression: Arc<Mutex<Option<String>>>,
    outbound_tx: Sender<ClipboardWrite>,
}

impl ClipboardHandler for Handler {
    fn on_clipboard_change(&mut self) {
        let text = match self.ctx.get_text() {
            Ok(t) => t,
            Err(e) => {
                trace!(error = %e, "clipboard change without text content; ignoring");
                return;
            }
        };

        // Sticky echo suppression: if the current text matches what we last
        // applied from JetKVM, swallow it. Stays armed until the user copies
        // something different — which also handles platforms that fire the
        // event multiple times per set_text.
        {
            let last = self.suppression.lock().unwrap();
            if last.as_deref() == Some(text.as_str()) {
                trace!("suppressing echo of inbound apply");
                return;
            }
        }

        debug!(bytes = text.len(), "local clipboard changed; forwarding");
        let cw = text_to_clipboard_write(text);
        match self.outbound_tx.try_send(cw) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                warn!("outbound clipboard channel full; dropping CLIPBOARD_WRITE");
            }
            Err(TrySendError::Disconnected(_)) => {
                trace!("outbound clipboard channel closed; watcher is now a no-op");
            }
        }
    }
}

/// Pull a usable text representation out of `cw`, if any.
///
/// v1 only emits / accepts `text/plain;charset=utf-8` with identity encoding.
/// Future versions can extend this to handle `text/plain`, decompress
/// representations encoded with deflate/lz4, or pick best-match HTML/RTF.
fn extract_text(cw: &ClipboardWrite) -> Option<String> {
    for rep in &cw.formats {
        if rep.mime_id == MimeId::TEXT_PLAIN_UTF8 && rep.encoding == Encoding::Identity {
            return std::str::from_utf8(&rep.data).ok().map(str::to_owned);
        }
    }
    None
}

fn text_to_clipboard_write(text: String) -> ClipboardWrite {
    ClipboardWrite {
        formats: vec![Representation {
            mime_id: MimeId::TEXT_PLAIN_UTF8,
            mime_literal: String::new(),
            encoding: Encoding::Identity,
            data: text.into_bytes(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cw_text(s: &str) -> ClipboardWrite {
        text_to_clipboard_write(s.to_string())
    }

    #[test]
    fn extract_text_finds_utf8_identity() {
        let cw = cw_text("hello");
        assert_eq!(extract_text(&cw).as_deref(), Some("hello"));
    }

    #[test]
    fn extract_text_skips_compressed_and_other_mime() {
        let cw = ClipboardWrite {
            formats: vec![
                Representation {
                    mime_id: MimeId::TEXT_PLAIN_UTF8,
                    mime_literal: String::new(),
                    encoding: Encoding::Deflate,
                    data: vec![0xCA, 0xFE],
                },
                Representation {
                    mime_id: MimeId::IMAGE_PNG,
                    mime_literal: String::new(),
                    encoding: Encoding::Identity,
                    data: vec![0x89, b'P', b'N', b'G'],
                },
            ],
        };
        assert!(extract_text(&cw).is_none());
    }

    #[test]
    fn extract_text_skips_non_utf8_bytes() {
        let cw = ClipboardWrite {
            formats: vec![Representation {
                mime_id: MimeId::TEXT_PLAIN_UTF8,
                mime_literal: String::new(),
                encoding: Encoding::Identity,
                data: vec![0xFF, 0xFE, 0xFD],
            }],
        };
        assert!(extract_text(&cw).is_none());
    }

    #[test]
    fn text_to_clipboard_write_roundtrips() {
        let original = "🙃 unicode test";
        let cw = cw_text(original);
        assert_eq!(cw.formats.len(), 1);
        assert_eq!(cw.formats[0].mime_id, MimeId::TEXT_PLAIN_UTF8);
        assert_eq!(cw.formats[0].encoding, Encoding::Identity);
        assert_eq!(extract_text(&cw).as_deref(), Some(original));
    }

    // Suppression logic: we test the pure decision without touching the OS
    // clipboard. The handler's logic is `last.as_deref() == Some(text.as_str())`
    // — that's just a string compare, but it's worth pinning the contract.
    #[test]
    fn suppression_matches_exact_text() {
        let last: Option<String> = Some("hello".to_string());
        assert_eq!(last.as_deref(), Some("hello"));
        assert_ne!(last.as_deref(), Some("HELLO"));
        assert_ne!(last.as_deref(), Some("hello world"));
    }

    #[test]
    fn suppression_misses_when_unset() {
        let last: Option<String> = None;
        assert!(last.as_deref() != Some("anything"));
    }
}
