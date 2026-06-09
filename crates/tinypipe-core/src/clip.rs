//! Clipboard sync planner for `FEATURE_CLIPBOARD_V1`.
//!
//! This is the clipboard feature's **control plane**: it turns OS clipboard
//! snapshots into `ClipboardOffer`s, decides which inbound representations to
//! apply inline vs. pull, and applies received content to the OS clipboard.
//! The actual byte movement is the shared [`crate::stream`] engine — this
//! driver only plans (it returns specs the session loop feeds to the engine)
//! and does OS clipboard I/O. It holds no streams and no tasks.
//!
//! A new `ClipboardOffer` supersedes the previous one. Echo suppression (so
//! applying an inbound write doesn't re-broadcast) lives in [`ClipboardBridge`].

use std::sync::Arc;

use tracing::{debug, trace, warn};

use tinypipe_protocol::v1::{
    envelope, stream_close, stream_open, ClipboardOffer, Compression, Envelope, Payload,
    Representation as WireRep, StreamClose, StreamOpen,
};
use tinypipe_protocol::{bare_mime, codec, is_async_clipboard_mime};

use crate::clipboard::{ClipboardBridge, Representation};
use crate::stream::{
    compress_oneshot, decompress_oneshot, ItemMeta, Source, MAX_INBOUND_MEM_BYTES,
};
use crate::transport::PeerCapabilities;

/// Inline representations greedily while the offer envelope stays under the
/// 64 KiB frame cap (~2 KiB reserved for the surrounding protobuf fields). A
/// lone small representation uses almost the whole budget; the rest stream.
const OFFER_INLINE_BUDGET: usize = 62 * 1024;
/// Below this uncompressed size, compressing isn't worth the overhead.
const COMPRESS_MIN_BYTES: usize = 256;

/// One representation we announced but did NOT inline, kept so we can answer a
/// peer's `StreamOpen`. The bytes are stored **already compressed** (computed
/// once in `build_offer`), so streaming re-frames them as-is — no second
/// compression pass — and the receiver decodes with the offer's declared
/// `compression`. Keyed by the wire `index` (not a vec position, since inlined
/// reps leave gaps); `take`n on first serve (a representation is pulled once).
struct OutRep {
    index: u32,
    encoded: Option<Vec<u8>>,
}

struct OutboundOffer {
    clipboard_id: u32,
    reps: Vec<OutRep>,
}

/// A non-inlined representation the peer offered that we want to pull. The
/// session loop turns each into a `StreamEngine::open_inbound` + `StreamOpen`.
pub struct InboundReq {
    pub clipboard_id: u32,
    pub index: u32,
    pub compression: Compression,
    pub size: u64,
    pub meta: ItemMeta,
}

/// What to do with a peer's `StreamOpen`.
pub enum StreamOpenOutcome {
    /// Stream this representation to the peer (session spawns the task).
    Spawn {
        stream_id: u32,
        source: Source,
        compression: Compression,
    },
    /// Can't serve it — send this `StreamClose` back instead.
    Reply(Envelope),
}

pub struct ClipDriver {
    bridge: Arc<ClipboardBridge>,
    peer: Option<PeerCapabilities>,
    next_clipboard_id: u32,
    last_outbound: Option<OutboundOffer>,
    last_inbound_clipboard_id: u32,
}

impl ClipDriver {
    pub fn new(bridge: Arc<ClipboardBridge>) -> Self {
        Self {
            bridge,
            peer: None,
            next_clipboard_id: 0,
            last_outbound: None,
            last_inbound_clipboard_id: 0,
        }
    }

    pub fn set_peer(&mut self, caps: PeerCapabilities) {
        self.peer = Some(caps);
    }

    /// Drop offer bookkeeping — called on a fresh `Hello` and on disconnect.
    /// (In-flight streams are torn down by the engine's own `reset`.)
    pub fn reset(&mut self) {
        self.last_outbound = None;
        self.last_inbound_clipboard_id = 0;
    }

    pub fn peer_connected(&self) -> bool {
        self.peer.is_some()
    }

    fn peer_supports_clipboard(&self) -> bool {
        self.peer
            .as_ref()
            .map(|p| p.supports_feature(tinypipe_protocol::v1::Feature::ClipboardV1))
            .unwrap_or(false)
    }

    pub fn should_suppress(&self, rep: &Representation) -> bool {
        self.bridge.is_suppressed(&rep.mime, &rep.bytes)
    }

    // ─── Outbound: local clipboard change → ClipboardOffer ──────────────────

    /// Build a `ClipboardOffer` from a fresh clipboard snapshot, inlining the
    /// small representations and remembering the rest for streaming. Returns
    /// `None` when nothing is forwardable or no clipboard-capable peer engaged.
    pub async fn build_offer(&mut self, reps: Vec<Representation>) -> Option<Envelope> {
        if !self.peer_supports_clipboard() {
            trace!("local clipboard change ignored — no peer, or peer lacks FEATURE_CLIPBOARD_V1");
            return None;
        }
        let reps: Vec<Representation> = reps
            .into_iter()
            .filter(|r| is_async_clipboard_mime(&r.mime))
            .collect();
        if reps.is_empty() {
            return None;
        }

        self.next_clipboard_id = self.next_clipboard_id.wrapping_add(1).max(1);
        let clipboard_id = self.next_clipboard_id;

        let mut wire = Vec::with_capacity(reps.len());
        let mut out = Vec::with_capacity(reps.len());
        let mut inline_budget = OFFER_INLINE_BUDGET;

        for (index, rep) in reps.into_iter().enumerate() {
            let index = index as u32;
            let compression = self.choose_compression(&rep.mime, rep.bytes.len());
            let size = rep.bytes.len() as u64;
            // Compress exactly once. Inline if it fits the running budget;
            // otherwise keep the compressed bytes for streaming (so the pull
            // re-frames them rather than compressing a second time).
            let encoded = match compress_oneshot(compression, &rep.bytes).await {
                Ok(e) => e,
                Err(e) => {
                    warn!(mime = %rep.mime, error = %e, "compress failed; skipping representation");
                    continue;
                }
            };
            let inline = if encoded.len() <= inline_budget {
                inline_budget -= encoded.len();
                Some(encoded)
            } else {
                out.push(OutRep {
                    index,
                    encoded: Some(encoded),
                });
                None
            };
            wire.push(WireRep {
                index,
                file_name: None, // Phase 1: content forms only; files arrive with drag.
                mime: rep.mime,
                size,
                compression: compression as i32,
                inline,
            });
        }

        if wire.is_empty() {
            return None;
        }

        self.last_outbound = Some(OutboundOffer {
            clipboard_id,
            reps: out,
        });
        debug!(clipboard_id, formats = wire.len(), "sending ClipboardOffer");
        Some(codec::envelope_with(envelope::Message::ClipboardOffer(
            ClipboardOffer {
                clipboard_id,
                payload: Some(Payload {
                    representations: wire,
                }),
            },
        )))
    }

    /// Best mutually-supported algorithm for a representation, or NONE.
    /// Delegates to [`pick_compression`]; see it for the preference policy.
    fn choose_compression(&self, mime: &str, len: usize) -> Compression {
        match self.peer.as_ref() {
            Some(peer) => pick_compression(peer, mime, len),
            None => Compression::None,
        }
    }

    // ─── Inbound ────────────────────────────────────────────────────────────

    /// A peer announced a clipboard event. Apply the inlined representations
    /// immediately and return the rest as pull requests for the session loop.
    pub async fn handle_offer(&mut self, offer: ClipboardOffer) -> Vec<InboundReq> {
        if offer.clipboard_id <= self.last_inbound_clipboard_id {
            trace!(
                clipboard_id = offer.clipboard_id,
                "ignoring stale clipboard offer"
            );
            return Vec::new();
        }
        self.last_inbound_clipboard_id = offer.clipboard_id;

        let payload = offer.payload.unwrap_or_default();
        let mut reqs = Vec::new();
        for rep in payload.representations {
            if !is_async_clipboard_mime(&rep.mime) {
                debug!(mime = %rep.mime, "dropping non-async-clipboard MIME");
                continue;
            }
            if rep.size > MAX_INBOUND_MEM_BYTES as u64 {
                warn!(mime = %rep.mime, size = rep.size, "inbound representation exceeds in-memory limit; skipping");
                continue;
            }
            let compression =
                Compression::try_from(rep.compression).unwrap_or(Compression::Unspecified);
            match rep.inline {
                Some(encoded) => {
                    match decompress_oneshot(compression, &encoded, rep.size as usize).await {
                        Ok(bytes) => self.apply(&rep.mime, bytes),
                        Err(e) => warn!(mime = %rep.mime, error = %e, "inline decode failed"),
                    }
                }
                None => reqs.push(InboundReq {
                    clipboard_id: offer.clipboard_id,
                    index: rep.index,
                    compression,
                    size: rep.size,
                    meta: ItemMeta {
                        mime: rep.mime,
                        file_name: rep.file_name,
                    },
                }),
            }
        }
        reqs
    }

    /// Build the `StreamOpen` envelope for a pull request (using the engine's
    /// allocated `stream_id`).
    pub fn stream_open_for(&self, req: &InboundReq, stream_id: u32) -> Envelope {
        codec::envelope_with(envelope::Message::StreamOpen(StreamOpen {
            stream_id,
            source: Some(stream_open::Source::ClipboardItem(
                stream_open::ClipboardItem {
                    clipboard_id: req.clipboard_id,
                    index: req.index,
                },
            )),
        }))
    }

    /// The peer wants to pull one of our announced representations. Matches the
    /// pulled `index` against the stored reps (not by vec position — inlined
    /// reps leave gaps) and hands over the already-compressed bytes by move.
    pub fn handle_stream_open(&mut self, open: StreamOpen) -> StreamOpenOutcome {
        let stream_id = open.stream_id;
        let Some(stream_open::Source::ClipboardItem(item)) = open.source else {
            return StreamOpenOutcome::Reply(stream_unavailable(stream_id));
        };
        let Some(local) = self.last_outbound.as_mut() else {
            return StreamOpenOutcome::Reply(stream_unavailable(stream_id));
        };
        if item.clipboard_id != local.clipboard_id {
            return StreamOpenOutcome::Reply(stream_unavailable(stream_id));
        }
        let Some(rep) = local.reps.iter_mut().find(|r| r.index == item.index) else {
            return StreamOpenOutcome::Reply(stream_unavailable(stream_id));
        };
        match rep.encoded.take() {
            // Bytes are already compressed; stream them as-is (engine
            // compression NONE) — the receiver decodes with the offer's algo.
            Some(bytes) => StreamOpenOutcome::Spawn {
                stream_id,
                source: Source::Mem(bytes),
                compression: Compression::None,
            },
            None => StreamOpenOutcome::Reply(stream_unavailable(stream_id)), // already served
        }
    }

    /// Apply one received representation to the OS clipboard.
    pub fn apply(&self, mime: &str, bytes: Vec<u8>) {
        let rep = Representation {
            mime: mime.to_string(),
            bytes,
        };
        if let Err(e) = self.bridge.apply(&rep) {
            warn!(mime = %mime, error = %e, "apply to OS clipboard failed");
        }
    }
}

fn stream_unavailable(stream_id: u32) -> Envelope {
    codec::envelope_with(envelope::Message::StreamClose(StreamClose {
        stream_id,
        status: stream_close::Status::StreamStatusUnavailable as i32,
    }))
}

/// Pick the best mutually-supported codec for a representation, or NONE.
/// Text-like content prefers BROTLI (best ratio); everything else prefers ZSTD
/// (speed). Either way we fall back along the list to whatever the peer can
/// decode, and skip compression for tiny or already-compressed data.
fn pick_compression(peer: &PeerCapabilities, mime: &str, len: usize) -> Compression {
    if len < COMPRESS_MIN_BYTES || !is_compressible(mime) {
        return Compression::None;
    }
    let preference = if is_text_like(mime) {
        [Compression::Brotli, Compression::Zstd, Compression::Deflate]
    } else {
        [Compression::Zstd, Compression::Brotli, Compression::Deflate]
    };
    preference
        .into_iter()
        .find(|algo| peer.compressions.contains(algo))
        .unwrap_or(Compression::None)
}

/// Whether a MIME is text-like enough that Brotli's higher ratio is worth its
/// slower encode. Covers `text/*`, the `+xml`/`+json` structured suffixes, and
/// a few common bare structured-text types.
fn is_text_like(mime: &str) -> bool {
    let bare = bare_mime(mime);
    bare.starts_with("text/")
        || bare.ends_with("+xml")
        || bare.ends_with("+json")
        || matches!(
            bare.as_str(),
            "application/json" | "application/xml" | "application/javascript"
        )
}

/// Whether it's worth compressing a representation of this MIME — a *denylist*
/// so unknown/text-like content gets compressed and only already-compressed
/// container/media types are skipped.
fn is_compressible(mime: &str) -> bool {
    let bare = bare_mime(mime);
    if bare == "image/svg+xml" {
        return true; // SVG is XML text
    }
    if bare.starts_with("image/")
        || bare.starts_with("video/")
        || bare.starts_with("audio/")
        || bare.starts_with("font/")
    {
        return false;
    }
    !matches!(
        bare.as_str(),
        "application/zip"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-bzip2"
            | "application/x-xz"
            | "application/x-7z-compressed"
            | "application/x-rar-compressed"
            | "application/vnd.rar"
            | "application/zstd"
            | "application/x-zstd"
            | "application/x-lz4"
            // Unknown binary: assume it's already packed rather than burn CPU.
            | "application/octet-stream"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::PeerCapabilities;

    fn peer(compressions: Vec<Compression>) -> PeerCapabilities {
        PeerCapabilities {
            compressions,
            features: vec![],
        }
    }

    const ALL: [Compression; 4] = [
        Compression::None,
        Compression::Deflate,
        Compression::Zstd,
        Compression::Brotli,
    ];

    #[test]
    fn compressible_denylist() {
        for m in [
            "text/plain;charset=utf-8",
            "text/html",
            "text/uri-list",
            "image/svg+xml",
            "application/json",
        ] {
            assert!(is_compressible(m), "{m} should compress");
        }
        for m in [
            "image/png",
            "image/jpeg",
            "video/mp4",
            "audio/mpeg",
            "application/zip",
            "application/octet-stream",
            "font/woff2",
        ] {
            assert!(!is_compressible(m), "{m} should not compress");
        }
    }

    #[test]
    fn text_like_classification() {
        for m in [
            "text/plain;charset=utf-8",
            "text/html",
            "text/uri-list",
            "image/svg+xml",
            "application/json",
            "application/xml",
            "application/ld+json",
        ] {
            assert!(is_text_like(m), "{m} should be text-like");
        }
        for m in ["image/png", "application/zip", "application/octet-stream"] {
            assert!(!is_text_like(m), "{m} should not be text-like");
        }
    }

    #[test]
    fn pick_prefers_brotli_for_text_zstd_for_binary() {
        let p = peer(ALL.to_vec());
        let big = COMPRESS_MIN_BYTES + 1;
        // Text-like → Brotli wins.
        assert_eq!(pick_compression(&p, "text/html", big), Compression::Brotli);
        assert_eq!(
            pick_compression(&p, "image/svg+xml", big),
            Compression::Brotli
        );
        // Compressible but not text-like → Zstd.
        assert_eq!(
            pick_compression(&p, "application/x-tar", big),
            Compression::Zstd
        );
        // Already-compressed / tiny → NONE.
        assert_eq!(pick_compression(&p, "image/png", big), Compression::None);
        assert_eq!(pick_compression(&p, "text/html", 8), Compression::None);
    }

    #[test]
    fn pick_falls_back_to_what_peer_can_decode() {
        let big = COMPRESS_MIN_BYTES + 1;
        // No Brotli/Zstd → text falls back to Deflate.
        let p = peer(vec![Compression::None, Compression::Deflate]);
        assert_eq!(
            pick_compression(&p, "text/plain", big),
            Compression::Deflate
        );
        // Brotli but no Zstd → binary falls back to Brotli before Deflate.
        let p = peer(vec![
            Compression::None,
            Compression::Deflate,
            Compression::Brotli,
        ]);
        assert_eq!(
            pick_compression(&p, "application/x-tar", big),
            Compression::Brotli
        );
        // Only NONE → never compress, even text.
        let p = peer(vec![Compression::None]);
        assert_eq!(pick_compression(&p, "text/plain", big), Compression::None);
    }
}
