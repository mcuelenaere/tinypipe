//! Clipboard sync planner for `FEATURE_CLIPBOARD_V1`.
//!
//! This is the clipboard feature's **control plane**: it turns OS clipboard
//! snapshots into `ClipboardOffer`s, decides which inbound representations to
//! decode inline vs. pull, and applies received content to the OS clipboard.
//! The actual byte movement is the shared [`crate::stream`] engine — this
//! driver only plans (it returns specs the session loop feeds to the engine)
//! and does OS clipboard I/O. It holds no streams and no tasks.
//!
//! Inbound apply is **collect-then-write**: a clipboard item's reps (inline +
//! streamed) are gathered by `clipboard_id`, and once every one is in hand the
//! whole set is written with a single [`ClipboardSink::apply_all`]. Applying
//! flavor-by-flavor as each arrived would collapse a multi-flavor item to
//! whichever write landed last.
//!
//! A new `ClipboardOffer` supersedes the previous one — dropping any still
//! partially-collected item. Echo suppression (so applying an inbound write
//! doesn't re-broadcast) lives in [`ClipboardSink`].

use std::collections::HashMap;
use std::sync::Arc;

use tracing::{debug, trace, warn};

use tinypipe_protocol::v1::{
    envelope, stream_close, stream_open, ClipboardOffer, Compression, Envelope, Payload,
    Representation as WireRep, StreamClose, StreamOpen,
};
use tinypipe_protocol::{bare_mime, codec, is_valid_mime};

use crate::clipboard::{ClipboardSink, Representation};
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
    /// Wire index — the peer's handle for this rep, echoed back in `StreamOpen`.
    pub index: u32,
    /// Our local collection position in `InboundItem::slots`. Routing keys on
    /// this, not the peer-supplied `index`, so a malformed offer that reuses an
    /// index can't strand a slot.
    pub slot: usize,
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

/// An inbound clipboard item being assembled from its representations. Inline
/// reps land decoded at `handle_offer` time; streamed reps resolve as each
/// `Completed` arrives. Once every slot has resolved (to bytes or a failure)
/// the ready flavors are applied to the OS clipboard in one atomic write, so
/// the paste target keeps every flavor instead of just the last one written.
struct InboundItem {
    clipboard_id: u32,
    /// One slot per forwardable flavor, in offer order. A stream is routed back
    /// to its slot by position (`InboundReq::slot`), never by the peer's index.
    slots: Vec<InboundSlot>,
}

struct InboundSlot {
    mime: String,
    state: SlotState,
}

enum SlotState {
    /// Streamed rep still awaiting its bytes.
    Pending,
    /// Decoded inline, or a stream that finished — ready to apply.
    Ready(Vec<u8>),
    /// A stream that errored/closed without success — excluded from the write
    /// so the rest of the item can still apply.
    Failed,
}

pub struct ClipDriver {
    bridge: Arc<dyn ClipboardSink>,
    peer: Option<PeerCapabilities>,
    next_clipboard_id: u32,
    last_outbound: Option<OutboundOffer>,
    last_inbound_clipboard_id: u32,
    /// Inbound clipboard item currently being collected, if any. A newer offer
    /// supersedes — and drops — a still-incomplete one.
    pending_inbound: Option<InboundItem>,
    /// Maps an in-flight inbound stream id to the slot position it resolves in
    /// `pending_inbound`.
    inbound_streams: HashMap<u32, usize>,
}

impl ClipDriver {
    pub fn new(bridge: Arc<dyn ClipboardSink>) -> Self {
        Self {
            bridge,
            peer: None,
            next_clipboard_id: 0,
            last_outbound: None,
            last_inbound_clipboard_id: 0,
            pending_inbound: None,
            inbound_streams: HashMap::new(),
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
        self.pending_inbound = None;
        self.inbound_streams.clear();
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
        // The read path only produces mapped, well-formed MIMEs — this is a
        // defensive backstop, not policy.
        let reps: Vec<Representation> = reps
            .into_iter()
            .filter(|r| is_valid_mime(&r.mime))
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

    /// A peer announced a clipboard event. Start collecting the item: decode
    /// the inline reps now, record a slot for each streamed rep, and return the
    /// streamed ones as pull requests for the session loop. The ready flavors
    /// are applied to the OS clipboard only once *every* slot has resolved (see
    /// [`Self::on_stream_complete`] / [`Self::on_stream_failed`]) — so a
    /// multi-flavor item lands atomically.
    ///
    /// `apply_all` writes any well-formed MIME generically, so collection only
    /// drops malformed MIMEs, oversized reps, and flavors with an unknown/unset
    /// compression — never stranding the item on (or wasting a pull stream
    /// for) a rep we couldn't apply.
    pub async fn handle_offer(&mut self, offer: ClipboardOffer) -> Vec<InboundReq> {
        if offer.clipboard_id <= self.last_inbound_clipboard_id {
            trace!(
                clipboard_id = offer.clipboard_id,
                "ignoring stale clipboard offer"
            );
            return Vec::new();
        }
        self.last_inbound_clipboard_id = offer.clipboard_id;

        // A newer offer supersedes any partially-collected older item. (Its
        // in-flight streams, if any, are dropped here; should they resolve
        // late, `on_stream_complete`/`on_stream_failed` find no matching slot
        // and ignore them.)
        self.pending_inbound = None;
        self.inbound_streams.clear();

        let payload = offer.payload.unwrap_or_default();
        let mut reqs = Vec::new();
        let mut slots: Vec<InboundSlot> = Vec::new();
        for rep in payload.representations {
            if !is_valid_mime(&rep.mime) {
                debug!(mime = %rep.mime, "dropping malformed clipboard MIME");
                continue;
            }
            if rep.size > MAX_INBOUND_MEM_BYTES as u64 {
                warn!(mime = %rep.mime, size = rep.size, "inbound representation exceeds in-memory limit; skipping");
                continue;
            }
            let compression =
                Compression::try_from(rep.compression).unwrap_or(Compression::Unspecified);
            if compression == Compression::Unspecified {
                warn!(mime = %rep.mime, "dropping rep with unknown/unset compression");
                continue;
            }
            match rep.inline {
                Some(encoded) => {
                    match decompress_oneshot(compression, &encoded, rep.size as usize).await {
                        Ok(bytes) => slots.push(InboundSlot {
                            mime: rep.mime,
                            state: SlotState::Ready(bytes),
                        }),
                        // A flavor that won't decode is simply absent — the rest
                        // of the item can still apply without it.
                        Err(e) => {
                            warn!(mime = %rep.mime, error = %e, "inline decode failed; dropping flavor")
                        }
                    }
                }
                None => {
                    let slot = slots.len();
                    slots.push(InboundSlot {
                        mime: rep.mime.clone(),
                        state: SlotState::Pending,
                    });
                    reqs.push(InboundReq {
                        clipboard_id: offer.clipboard_id,
                        index: rep.index,
                        slot,
                        compression,
                        size: rep.size,
                        meta: ItemMeta {
                            mime: rep.mime,
                            file_name: rep.file_name,
                        },
                    });
                }
            }
        }

        if slots.is_empty() {
            return Vec::new();
        }
        self.pending_inbound = Some(InboundItem {
            clipboard_id: offer.clipboard_id,
            slots,
        });
        // If every flavor was inline, the item is already resolved — apply now.
        // Otherwise the streamed slots resolve via on_stream_complete/failed.
        self.try_apply_pending();
        reqs
    }

    /// Build the `StreamOpen` envelope for a pull request (using the engine's
    /// allocated `stream_id`) and remember which pending slot that stream
    /// resolves, so its completion routes back to the right flavor.
    pub fn stream_open_for(&mut self, req: &InboundReq, stream_id: u32) -> Envelope {
        if self
            .pending_inbound
            .as_ref()
            .is_some_and(|item| item.clipboard_id == req.clipboard_id)
        {
            self.inbound_streams.insert(stream_id, req.slot);
        }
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

    /// A pulled inbound stream finished: store its bytes in the slot it
    /// resolves. Once every slot has resolved, the ready flavors are applied to
    /// the OS clipboard in one atomic write.
    pub fn on_stream_complete(&mut self, stream_id: u32, bytes: Vec<u8>) {
        self.resolve_slot(stream_id, SlotState::Ready(bytes));
    }

    /// A pulled inbound stream failed (decode error, oversize, or a non-success
    /// close): mark its slot `Failed` so it's excluded from the write but no
    /// longer blocks the item — the remaining flavors still apply, instead of
    /// the whole item silently stranding.
    pub fn on_stream_failed(&mut self, stream_id: u32) {
        self.resolve_slot(stream_id, SlotState::Failed);
    }

    /// Route a finished/failed stream to its slot (by position, not the peer's
    /// index) and re-check whether the item is ready to apply.
    fn resolve_slot(&mut self, stream_id: u32, state: SlotState) {
        let Some(slot) = self.inbound_streams.remove(&stream_id) else {
            trace!(stream_id, "stream not tracked (stale/superseded); ignoring");
            return;
        };
        if let Some(item) = self.pending_inbound.as_mut() {
            if let Some(s) = item.slots.get_mut(slot) {
                s.state = state;
            }
        }
        self.try_apply_pending();
    }

    /// Once every slot has resolved (to bytes or a failure), write the ready
    /// flavors to the OS clipboard in a single atomic `set` and clear the
    /// pending state. A no-op while any streamed slot is still `Pending`.
    fn try_apply_pending(&mut self) {
        let resolved = self.pending_inbound.as_ref().is_some_and(|item| {
            item.slots
                .iter()
                .all(|s| !matches!(s.state, SlotState::Pending))
        });
        if !resolved {
            return;
        }
        let item = self.pending_inbound.take().unwrap();
        self.inbound_streams.clear();
        let clipboard_id = item.clipboard_id;
        let reps: Vec<Representation> = item
            .slots
            .into_iter()
            .filter_map(|s| match s.state {
                SlotState::Ready(bytes) => Some(Representation {
                    mime: s.mime,
                    bytes,
                }),
                SlotState::Pending | SlotState::Failed => None,
            })
            .collect();
        if reps.is_empty() {
            warn!(
                clipboard_id,
                "clipboard item had no applicable flavor; nothing applied"
            );
            return;
        }
        debug!(
            clipboard_id,
            flavors = reps.len(),
            "applying clipboard item"
        );
        if let Err(e) = self.bridge.apply_all(&reps) {
            warn!(error = %e, "apply_all to OS clipboard failed");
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
    // ZIP-container types (epub, OOXML's docx/xlsx/pptx, ODF…) declare it in
    // the suffix.
    if bare.ends_with("+zip") {
        return false;
    }
    !matches!(
        bare.as_str(),
        "application/pdf"
            | "application/zip"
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
            "application/pdf",
            "application/epub+zip",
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

    // ─── Inbound collect-then-apply ──────────────────────────────────────────

    use std::sync::Mutex;

    use crate::clipboard::{ClipboardError, MIME_TEXT_HTML, MIME_TEXT_PLAIN};

    /// In-memory [`ClipboardSink`] that records every `apply_all` call so a test
    /// can assert how many atomic writes happened and which flavors each
    /// carried. (The real `ClipboardBridge` needs a windowing session.)
    struct RecordingSink {
        writes: Mutex<Vec<Vec<Representation>>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                writes: Mutex::new(Vec::new()),
            }
        }
        fn writes(&self) -> Vec<Vec<Representation>> {
            self.writes.lock().unwrap().clone()
        }
    }

    impl ClipboardSink for RecordingSink {
        fn apply_all(&self, reps: &[Representation]) -> Result<(), ClipboardError> {
            self.writes.lock().unwrap().push(reps.to_vec());
            Ok(())
        }
        fn is_suppressed(&self, _mime: &str, _bytes: &[u8]) -> bool {
            false
        }
    }

    fn driver_with_sink() -> (ClipDriver, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::new());
        let bridge: Arc<dyn ClipboardSink> = sink.clone();
        (ClipDriver::new(bridge), sink)
    }

    fn inline_rep(index: u32, mime: &str, bytes: &[u8]) -> WireRep {
        WireRep {
            index,
            file_name: None,
            mime: mime.to_string(),
            size: bytes.len() as u64,
            compression: Compression::None as i32,
            inline: Some(bytes.to_vec()),
        }
    }

    fn streamed_rep(index: u32, mime: &str, size: u64) -> WireRep {
        WireRep {
            index,
            file_name: None,
            mime: mime.to_string(),
            size,
            compression: Compression::None as i32,
            inline: None,
        }
    }

    fn offer(clipboard_id: u32, representations: Vec<WireRep>) -> ClipboardOffer {
        ClipboardOffer {
            clipboard_id,
            payload: Some(Payload { representations }),
        }
    }

    /// A two-flavor item (text/html + text/plain), both inline, must reach the
    /// OS clipboard as ONE `apply_all` carrying BOTH flavors — never two writes
    /// (which would collapse to whichever landed last).
    #[tokio::test]
    async fn two_inline_flavors_apply_in_one_write() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                1,
                vec![
                    inline_rep(0, MIME_TEXT_HTML, b"<b>hi</b>"),
                    inline_rep(1, MIME_TEXT_PLAIN, b"hi"),
                ],
            ))
            .await;
        assert!(reqs.is_empty(), "both flavors inline → no pull requests");

        let writes = sink.writes();
        assert_eq!(writes.len(), 1, "exactly one atomic clipboard write");
        let reps = &writes[0];
        assert_eq!(reps.len(), 2, "both flavors written together");
        assert!(reps
            .iter()
            .any(|r| r.mime == MIME_TEXT_HTML && r.bytes == b"<b>hi</b>"));
        assert!(reps
            .iter()
            .any(|r| r.mime == MIME_TEXT_PLAIN && r.bytes == b"hi"));
    }

    /// With one inline + one streamed flavor, nothing is applied until the
    /// streamed flavor finishes; then the whole item lands in a single write.
    #[tokio::test]
    async fn streamed_flavor_collected_before_single_write() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                7,
                vec![
                    inline_rep(0, MIME_TEXT_HTML, b"<i>x</i>"),
                    streamed_rep(1, MIME_TEXT_PLAIN, 1),
                ],
            ))
            .await;
        assert_eq!(reqs.len(), 1, "the streamed flavor is a pull request");
        assert_eq!(reqs[0].index, 1);
        assert!(
            sink.writes().is_empty(),
            "no write while a flavor is pending"
        );

        // Mirror the session loop: open a stream for the pull request, register
        // it, then deliver its completed bytes.
        let stream_id = 42;
        let _ = driver.stream_open_for(&reqs[0], stream_id);
        driver.on_stream_complete(stream_id, b"x".to_vec());

        let writes = sink.writes();
        assert_eq!(writes.len(), 1, "one atomic write once the item is whole");
        let reps = &writes[0];
        assert_eq!(reps.len(), 2);
        assert!(reps
            .iter()
            .any(|r| r.mime == MIME_TEXT_HTML && r.bytes == b"<i>x</i>"));
        assert!(reps
            .iter()
            .any(|r| r.mime == MIME_TEXT_PLAIN && r.bytes == b"x"));
    }

    /// A newer offer drops a still-partial older item, and the older item's
    /// late stream completion must not produce a stray write.
    #[tokio::test]
    async fn newer_offer_supersedes_partial_item() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                1,
                vec![
                    inline_rep(0, MIME_TEXT_HTML, b"old"),
                    streamed_rep(1, MIME_TEXT_PLAIN, 8),
                ],
            ))
            .await;
        assert_eq!(reqs.len(), 1);
        let old_stream = 1;
        let _ = driver.stream_open_for(&reqs[0], old_stream);
        assert!(sink.writes().is_empty(), "older item is still incomplete");

        // Offer 2 arrives before offer 1's stream finished; it's all-inline so
        // it applies immediately as a single write.
        let reqs2 = driver
            .handle_offer(offer(2, vec![inline_rep(0, MIME_TEXT_PLAIN, b"new")]))
            .await;
        assert!(reqs2.is_empty());
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].bytes, b"new");

        // The superseded item's stream completing late is ignored.
        driver.on_stream_complete(old_stream, b"late".to_vec());
        assert_eq!(sink.writes().len(), 1, "stale stream must not write");
    }

    /// A streamed flavor that FAILS must not strand the whole item: the rest of
    /// the item still applies (regression guard for the collect-then-apply bug).
    #[tokio::test]
    async fn failed_stream_still_applies_remaining_flavors() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                3,
                vec![
                    inline_rep(0, MIME_TEXT_HTML, b"<b>keep me</b>"),
                    streamed_rep(1, MIME_TEXT_PLAIN, 8),
                ],
            ))
            .await;
        assert_eq!(reqs.len(), 1);
        assert!(
            sink.writes().is_empty(),
            "nothing applied while a slot is pending"
        );

        let stream_id = 9;
        let _ = driver.stream_open_for(&reqs[0], stream_id);
        driver.on_stream_failed(stream_id);

        let writes = sink.writes();
        assert_eq!(
            writes.len(),
            1,
            "the item still applies despite the failed flavor"
        );
        assert_eq!(writes[0].len(), 1, "only the surviving flavor is written");
        assert_eq!(writes[0][0].mime, MIME_TEXT_HTML);
        assert_eq!(writes[0][0].bytes, b"<b>keep me</b>");
    }

    /// If every flavor of an item fails, nothing is written (no empty `set`).
    #[tokio::test]
    async fn item_with_only_failed_flavors_writes_nothing() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(4, vec![streamed_rep(0, MIME_TEXT_PLAIN, 8)]))
            .await;
        assert_eq!(reqs.len(), 1);
        let sid = 1;
        let _ = driver.stream_open_for(&reqs[0], sid);
        driver.on_stream_failed(sid);
        assert!(sink.writes().is_empty(), "no surviving flavor -> no write");
    }

    /// A malformed MIME is dropped at collection time — never pulled, never
    /// stranding the item. The well-formed flavor still applies.
    #[tokio::test]
    async fn malformed_mime_dropped_not_stranded() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                5,
                vec![
                    inline_rep(0, MIME_TEXT_PLAIN, b"hi"),
                    streamed_rep(1, "not-a-mime", 100),
                ],
            ))
            .await;
        assert!(reqs.is_empty(), "the malformed flavor is not pulled");
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].mime, MIME_TEXT_PLAIN);
    }

    /// An item whose only flavor is malformed collects nothing and applies
    /// nothing (rather than pulling a doomed stream or emitting an empty `set`).
    #[tokio::test]
    async fn malformed_only_offer_collects_nothing() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(6, vec![inline_rep(0, "web text/custom", b"x")]))
            .await;
        assert!(reqs.is_empty());
        assert!(sink.writes().is_empty());
    }

    /// MIMEs beyond the legacy four are first-class now: `image/svg+xml` and
    /// `image/jpeg` flavors are collected and applied like any other.
    /// (Regression guard — svg used to pass the wire only to be dropped at
    /// collection by the old `is_applicable_mime` subset.)
    #[tokio::test]
    async fn generic_mimes_collect_and_apply() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                7,
                vec![
                    inline_rep(0, "image/svg+xml", b"<svg/>"),
                    inline_rep(1, "image/jpeg", b"\xff\xd8\xff"),
                ],
            ))
            .await;
        assert!(reqs.is_empty(), "both flavors are inline; nothing to pull");
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 2);
        assert_eq!(writes[0][0].mime, "image/svg+xml");
        assert_eq!(writes[0][1].mime, "image/jpeg");
        assert_eq!(writes[0][1].bytes, b"\xff\xd8\xff");
    }

    /// Outbound offers carry MIMEs beyond the legacy four verbatim; only
    /// malformed ones are filtered.
    #[tokio::test]
    async fn build_offer_passes_generic_mimes_through() {
        let (mut driver, _sink) = driver_with_sink();
        driver.set_peer(PeerCapabilities {
            compressions: vec![Compression::None],
            features: vec![tinypipe_protocol::v1::Feature::ClipboardV1],
        });
        let env = driver
            .build_offer(vec![
                Representation {
                    mime: "image/jpeg".into(),
                    bytes: b"\xff\xd8\xff".to_vec(),
                },
                Representation {
                    mime: "text/rtf".into(),
                    bytes: b"{\\rtf1}".to_vec(),
                },
                Representation {
                    mime: "not-a-mime".into(),
                    bytes: b"junk".to_vec(),
                },
            ])
            .await
            .expect("offer is built");
        let Some(envelope::Message::ClipboardOffer(offer)) = env.message else {
            panic!("expected ClipboardOffer envelope");
        };
        let mimes: Vec<String> = offer
            .payload
            .expect("payload present")
            .representations
            .into_iter()
            .map(|r| r.mime)
            .collect();
        assert_eq!(mimes, ["image/jpeg", "text/rtf"]);
    }

    /// A malformed offer reusing a wire `index` across two streamed reps must
    /// not strand a slot: routing is by our slot position, so both resolve.
    #[tokio::test]
    async fn duplicate_wire_index_does_not_strand() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                7,
                vec![
                    streamed_rep(0, MIME_TEXT_HTML, 8),
                    streamed_rep(0, MIME_TEXT_PLAIN, 8), // same wire index 0
                ],
            ))
            .await;
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].slot, 0);
        assert_eq!(reqs[1].slot, 1);

        let (s0, s1) = (10, 11);
        let _ = driver.stream_open_for(&reqs[0], s0);
        let _ = driver.stream_open_for(&reqs[1], s1);
        driver.on_stream_complete(s0, b"<b>x</b>".to_vec());
        assert!(sink.writes().is_empty(), "one slot still pending");
        driver.on_stream_complete(s1, b"x".to_vec());

        let writes = sink.writes();
        assert_eq!(
            writes.len(),
            1,
            "both distinct slots resolved despite the shared index"
        );
        assert_eq!(writes[0].len(), 2);
    }

    /// A streamed rep with an unknown/unset compression is dropped at collection
    /// time (it could never be decoded), not pulled into a doomed stream.
    #[tokio::test]
    async fn unspecified_compression_rep_dropped() {
        let (mut driver, sink) = driver_with_sink();
        let mut bad = streamed_rep(1, MIME_TEXT_PLAIN, 8);
        bad.compression = Compression::Unspecified as i32;
        let reqs = driver
            .handle_offer(offer(
                8,
                vec![inline_rep(0, MIME_TEXT_HTML, b"<b>y</b>"), bad],
            ))
            .await;
        assert!(
            reqs.is_empty(),
            "the undecodable streamed rep is not pulled"
        );
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].mime, MIME_TEXT_HTML);
    }
}
