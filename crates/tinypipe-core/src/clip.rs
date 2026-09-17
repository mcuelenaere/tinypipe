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
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use tracing::{debug, trace, warn};

use tinypipe_protocol::v1::{
    envelope, stream_close, stream_open, ClipboardOffer, Compression, Envelope, Payload,
    Representation as WireRep, StreamClose, StreamOpen,
};
use tinypipe_protocol::{bare_mime, codec, is_async_clipboard_mime};

use crate::clipboard::{
    is_applicable_mime, mime_for_file_name, uri_list_for_paths, ClipboardSink, LocalFlavor,
    Representation, MIME_URI_LIST,
};
use crate::files;
use crate::stream::{
    compress_oneshot, decompress_oneshot, ItemMeta, PullDest, PullReq, PullSource, Source,
    MAX_INBOUND_MEM_BYTES,
};
use crate::transport::PeerCapabilities;

/// Inline representations greedily while the offer envelope stays under the
/// 64 KiB frame cap (~2 KiB reserved for the surrounding protobuf fields). A
/// lone small representation uses almost the whole budget; the rest stream.
const OFFER_INLINE_BUDGET: usize = 62 * 1024;
/// Below this uncompressed size, compressing isn't worth the overhead.
const COMPRESS_MIN_BYTES: usize = 256;
/// A `.tinypipe-part-*` file younger than this belongs to a transfer that is
/// still running, so the orphan sweep leaves it alone.
const ORPHAN_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// One representation we announced but did NOT inline, kept so we can answer a
/// peer's `StreamOpen`. Keyed by the wire `index` (not a vec position, since
/// inlined reps leave gaps); `take`n on first serve — a representation is
/// pulled once, so a peer can't re-open streams for it indefinitely.
struct OutRep {
    index: u32,
    /// What to call this in a progress display: the file name, or the MIME of a
    /// content form.
    label: String,
    payload: Option<OutPayload>,
}

/// How an announced representation's bytes reach the streaming layer.
enum OutPayload {
    /// Content bytes, already compressed once in `build_offer`: the stream
    /// re-frames them as-is (engine compression `NONE`) and the receiver decodes
    /// with the algorithm the offer declared. No second compression pass.
    Encoded(Vec<u8>),
    /// A file, read from disk and compressed *on the fly* by the streaming task
    /// with the declared algorithm — the file is never held in memory, so its
    /// size is bounded by the disk rather than by RAM. (Compressing it up front
    /// like content isn't possible: we'd have to buffer the whole result.)
    File {
        path: PathBuf,
        compression: Compression,
    },
}

struct OutboundOffer {
    clipboard_id: u32,
    reps: Vec<OutRep>,
}

/// What to do with a peer's `StreamOpen`.
pub enum StreamOpenOutcome {
    /// Stream this representation to the peer (session spawns the task).
    Spawn {
        stream_id: u32,
        source: Source,
        compression: Compression,
        /// Human-readable name for the progress display.
        label: String,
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
    /// A content form, decoded inline or streamed to completion.
    Ready(Vec<u8>),
    /// A file, materialized on disk at this path (which may differ from the
    /// offered `file_name` if that name was already taken).
    ReadyFile(PathBuf),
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
    /// `clipboard_id` of the last item whose files we applied, so the next one
    /// can reclaim its directory. Survives `reset`: the files stay pasteable
    /// across a reconnect, and the id is all we need to find them again.
    applied_files_dir: Option<u32>,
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
            applied_files_dir: None,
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

    /// Drop the flavors that are just an echo of our own last inbound write, so
    /// applying a received item doesn't bounce it straight back.
    ///
    /// A file snapshot is all-or-nothing: the OS hands back file references, so
    /// the echo test is whether the `text/uri-list` we armed still describes
    /// exactly the paths now on the clipboard.
    pub fn filter_suppressed(&self, flavors: Vec<LocalFlavor>) -> Vec<LocalFlavor> {
        let files: Vec<PathBuf> = flavors
            .iter()
            .filter_map(|f| match f {
                LocalFlavor::File(p) => Some(p.clone()),
                LocalFlavor::Content(_) => None,
            })
            .collect();
        if !files.is_empty()
            && self
                .bridge
                .is_suppressed(MIME_URI_LIST, &uri_list_for_paths(&files))
        {
            trace!("clipboard file list is an echo of our own write; ignoring");
            return Vec::new();
        }
        flavors
            .into_iter()
            .filter(|f| match f {
                LocalFlavor::Content(rep) => !self.bridge.is_suppressed(&rep.mime, &rep.bytes),
                LocalFlavor::File(_) => true,
            })
            .collect()
    }

    /// Directory for one inbound clipboard item's files, created on demand.
    ///
    /// Per clipboard item, under a per-process root, so a superseded item's
    /// files can be reclaimed as a unit (see [`Self::try_apply_pending`]) and
    /// two agents never share a directory. Any temp debris a previous crash left
    /// in it is swept as we go.
    async fn prepare_files_dir(&self, clipboard_id: u32) -> PathBuf {
        let dir = clipboard_files_root().join(clipboard_id.to_string());
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            warn!(dir = %dir.display(), error = %e, "could not create clipboard file directory");
        }
        // Anything still called `.tinypipe-part-*` here is from a run that died;
        // a live transfer's temp file is younger than this.
        if let Err(e) = files::sweep_orphans(&dir, ORPHAN_MIN_AGE).await {
            trace!(dir = %dir.display(), error = %e, "orphan sweep failed");
        }
        dir
    }

    // ─── Outbound: local clipboard change → ClipboardOffer ──────────────────

    /// Build a `ClipboardOffer` from a fresh clipboard snapshot, inlining the
    /// small representations and remembering the rest for streaming. Returns
    /// `None` when nothing is forwardable or no clipboard-capable peer engaged.
    pub async fn build_offer(&mut self, flavors: Vec<LocalFlavor>) -> Option<Envelope> {
        if !self.peer_supports_clipboard() {
            trace!("local clipboard change ignored — no peer, or peer lacks FEATURE_CLIPBOARD_V1");
            return None;
        }
        if flavors.is_empty() {
            return None;
        }

        self.next_clipboard_id = self.next_clipboard_id.wrapping_add(1).max(1);
        let clipboard_id = self.next_clipboard_id;

        let mut wire = Vec::with_capacity(flavors.len());
        let mut out = Vec::with_capacity(flavors.len());
        let mut inline_budget = OFFER_INLINE_BUDGET;
        // Only announced representations consume an index, so the wire indices
        // stay dense even when a flavor is skipped.
        let mut index = 0u32;

        for flavor in flavors {
            match flavor {
                LocalFlavor::Content(rep) => {
                    if !is_async_clipboard_mime(&rep.mime) {
                        continue;
                    }
                    let compression = self.choose_compression(&rep.mime, rep.bytes.len());
                    let size = rep.bytes.len() as u64;
                    // Compress exactly once. Inline if it fits the running
                    // budget; otherwise keep the compressed bytes for streaming
                    // (so the pull re-frames them rather than compressing
                    // a second time).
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
                            label: rep.mime.clone(),
                            payload: Some(OutPayload::Encoded(encoded)),
                        });
                        None
                    };
                    wire.push(WireRep {
                        index,
                        file_name: None,
                        mime: rep.mime,
                        size,
                        compression: compression as i32,
                        inline,
                    });
                    index += 1;
                }
                LocalFlavor::File(path) => match self.announce_file(&path, index).await {
                    Some((rep, payload)) => {
                        let label = rep.file_name.clone().unwrap_or_else(|| rep.mime.clone());
                        wire.push(rep);
                        out.push(OutRep {
                            index,
                            label,
                            payload: Some(payload),
                        });
                        index += 1;
                    }
                    None => continue,
                },
            }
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

    /// Describe one copied file as a wire representation plus the payload we
    /// keep to serve its pull. Never reads the file — only `stat`s it, so the
    /// offer costs the same for a 10 KiB file and a 10 GiB one.
    ///
    /// Returns `None` for anything we can't stream as a single file: a
    /// directory (a recursive copy needs its own protocol work), a name that
    /// isn't valid UTF-8 or wouldn't survive the receiver's sanitizer, or a
    /// path that has already gone away.
    async fn announce_file(&self, path: &Path, index: u32) -> Option<(WireRep, OutPayload)> {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => {
                warn!(path = %path.display(), "clipboard file has no usable UTF-8 name; skipping");
                return None;
            }
        };
        // Check the name against the same rules the receiver enforces, so we
        // don't announce a file whose transfer is guaranteed to be refused.
        if let Err(e) = files::sanitize_file_name(name) {
            warn!(path = %path.display(), error = %e, "clipboard file name is not transferable; skipping");
            return None;
        }
        let meta = match tokio::fs::metadata(path).await {
            Ok(m) => m,
            Err(e) => {
                warn!(path = %path.display(), error = %e, "cannot stat clipboard file; skipping");
                return None;
            }
        };
        if !meta.is_file() {
            debug!(
                path = %path.display(),
                "skipping non-file clipboard entry (directory copies are not supported yet)"
            );
            return None;
        }
        let size = meta.len();
        let mime = mime_for_file_name(name);
        // `size` only decides whether compressing is worth it, so saturating is
        // fine on a 32-bit host.
        let compression = self.choose_compression(mime, size.min(usize::MAX as u64) as usize);
        trace!(name, size, ?compression, "announcing clipboard file");
        Some((
            WireRep {
                index,
                file_name: Some(name.to_string()),
                mime: mime.to_string(),
                size,
                compression: compression as i32,
                // Files always stream: inlining would mean reading the file
                // during the snapshot, which is what we're avoiding.
                inline: None,
            },
            OutPayload::File {
                path: path.to_path_buf(),
                compression,
            },
        ))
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
    /// Only flavors `apply_all` can actually write are collected; a flavor with
    /// an unknown/unset compression is also skipped. Either way we never strand
    /// the item on — or waste a pull stream for — a rep we couldn't apply.
    pub async fn handle_offer(&mut self, offer: ClipboardOffer) -> Vec<PullReq> {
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
        // Materialized lazily: only an offer that actually carries files needs
        // a directory on disk.
        let mut files_dir: Option<PathBuf> = None;

        for rep in payload.representations {
            // A file is applicable whatever its MIME — it lands as an OS file
            // reference, not as a rendered flavor. Content forms must be
            // something `apply_all` can actually write.
            let file_name = match &rep.file_name {
                Some(name) => match files::sanitize_file_name(name) {
                    Ok(safe) => Some(safe),
                    Err(e) => {
                        warn!(name = %name, error = %e, "rejecting unsafe inbound file name");
                        continue;
                    }
                },
                None => {
                    if !is_applicable_mime(&rep.mime) {
                        debug!(mime = %rep.mime, "dropping clipboard MIME we can't apply");
                        continue;
                    }
                    // Content forms are collected in RAM, so the declared size
                    // has to fit. (Files stream to disk and are bounded there.)
                    if rep.size > MAX_INBOUND_MEM_BYTES as u64 {
                        warn!(mime = %rep.mime, size = rep.size, "inbound representation exceeds in-memory limit; skipping");
                        continue;
                    }
                    None
                }
            };
            let compression =
                Compression::try_from(rep.compression).unwrap_or(Compression::Unspecified);
            if compression == Compression::Unspecified {
                warn!(mime = %rep.mime, "dropping rep with unknown/unset compression");
                continue;
            }

            let dest_dir = match &file_name {
                Some(_) => {
                    if files_dir.is_none() {
                        files_dir = Some(self.prepare_files_dir(offer.clipboard_id).await);
                    }
                    files_dir.clone()
                }
                None => None,
            };

            match rep.inline {
                // An inlined file still has to reach the disk, since the
                // clipboard hands out file references, not bytes.
                Some(encoded) => {
                    let decoded = match decompress_oneshot(
                        compression,
                        &encoded,
                        // A file's size isn't bounded by the RAM ceiling, but an
                        // *inlined* one arrived in a single frame, so it is.
                        rep.size.min(MAX_INBOUND_MEM_BYTES as u64) as usize,
                    )
                    .await
                    {
                        Ok(bytes) => bytes,
                        // A flavor that won't decode is simply absent — the rest
                        // of the item can still apply without it.
                        Err(e) => {
                            warn!(mime = %rep.mime, error = %e, "inline decode failed; dropping flavor");
                            continue;
                        }
                    };
                    let state = match (&file_name, &dest_dir) {
                        (Some(name), Some(dir)) => {
                            match write_inline_file(dir, name, &decoded).await {
                                Ok(path) => SlotState::ReadyFile(path),
                                Err(e) => {
                                    warn!(name = %name, error = %e, "could not materialize inlined file; dropping flavor");
                                    continue;
                                }
                            }
                        }
                        _ => SlotState::Ready(decoded),
                    };
                    slots.push(InboundSlot {
                        mime: rep.mime,
                        state,
                    });
                }
                None => {
                    let slot = slots.len();
                    slots.push(InboundSlot {
                        mime: rep.mime.clone(),
                        state: SlotState::Pending,
                    });
                    reqs.push(PullReq {
                        source: PullSource::Clipboard {
                            clipboard_id: offer.clipboard_id,
                            index: rep.index,
                        },
                        slot,
                        compression,
                        size: rep.size,
                        meta: ItemMeta {
                            mime: rep.mime,
                            // The sanitized form: the sink re-checks it, but this
                            // keeps what we announce and what we write identical.
                            file_name,
                        },
                        dest: match &dest_dir {
                            Some(dir) => PullDest::Dir(dir.clone()),
                            None => PullDest::Mem,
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
    pub fn stream_open_for(&mut self, req: &PullReq, stream_id: u32) -> Envelope {
        let same_item = matches!(
            req.source,
            PullSource::Clipboard { clipboard_id, .. }
                if self
                    .pending_inbound
                    .as_ref()
                    .is_some_and(|item| item.clipboard_id == clipboard_id)
        );
        if same_item {
            self.inbound_streams.insert(stream_id, req.slot);
        }
        req.source.stream_open(stream_id)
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
        let label = rep.label.clone();
        match rep.payload.take() {
            // Already compressed; stream as-is (engine compression NONE) — the
            // receiver decodes with the algorithm the offer declared.
            Some(OutPayload::Encoded(bytes)) => StreamOpenOutcome::Spawn {
                stream_id,
                source: Source::Mem(bytes),
                compression: Compression::None,
                label,
            },
            // Read from disk and compress as it goes.
            Some(OutPayload::File { path, compression }) => StreamOpenOutcome::Spawn {
                stream_id,
                source: Source::File(path),
                compression,
                label,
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

    /// A pulled inbound *file* landed on disk at `path` (already committed by
    /// the streaming layer). Resolves its slot the same way as a content form.
    pub fn on_stream_file_complete(&mut self, stream_id: u32, path: PathBuf) {
        self.resolve_slot(stream_id, SlotState::ReadyFile(path));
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

        let mut reps: Vec<Representation> = Vec::with_capacity(item.slots.len());
        let mut paths: Vec<PathBuf> = Vec::new();
        for slot in item.slots {
            match slot.state {
                SlotState::Ready(bytes) => reps.push(Representation {
                    mime: slot.mime,
                    bytes,
                }),
                SlotState::ReadyFile(path) => paths.push(path),
                SlotState::Pending | SlotState::Failed => {}
            }
        }
        // Every received file becomes one `text/uri-list` flavor, which the
        // bridge turns into a single set of OS file references — so pasting in
        // a file manager yields all of them, not just the last.
        let had_files = !paths.is_empty();
        if had_files {
            reps.push(Representation {
                mime: MIME_URI_LIST.to_string(),
                bytes: uri_list_for_paths(&paths),
            });
        }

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
            files = paths.len(),
            "applying clipboard item"
        );
        if let Err(e) = self.bridge.apply_all(&reps) {
            warn!(error = %e, "apply_all to OS clipboard failed");
            return;
        }
        if had_files {
            // The clipboard now points at this item's files, so the previous
            // item's are unreachable and can go. Deferring to here (rather than
            // to the next offer) keeps at most one item's files on disk.
            self.reclaim_previous_files(clipboard_id);
        }
    }

    /// Delete the files of the clipboard item this one just replaced.
    ///
    /// Spawned rather than awaited: `try_apply_pending` is called from the
    /// synchronous stream-completion path, and reclaiming disk space must never
    /// delay applying the clipboard.
    fn reclaim_previous_files(&mut self, current_id: u32) {
        if let Some(previous) = self.applied_files_dir.replace(current_id) {
            if previous == current_id {
                return;
            }
            let dir = clipboard_files_root().join(previous.to_string());
            tokio::spawn(async move {
                match tokio::fs::remove_dir_all(&dir).await {
                    Ok(()) => trace!(dir = %dir.display(), "reclaimed superseded clipboard files"),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        trace!(dir = %dir.display(), error = %e, "could not reclaim clipboard files")
                    }
                }
            });
        }
    }
}

/// Root for materialized inbound clipboard files. Per-process, so two agents on
/// one machine never share (or reclaim each other's) directories.
fn clipboard_files_root() -> PathBuf {
    std::env::temp_dir().join(format!("tinypipe-clipboard-{}", std::process::id()))
}

/// Write an inlined file representation to disk, so a small file that rode along
/// in the offer lands exactly like a streamed one — same sanitization, same
/// no-overwrite guarantee, same temp-then-rename.
async fn write_inline_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let (mut writer, handle) = files::create(dir, name, bytes.len() as u64)
        .await
        .map_err(io::Error::other)?;
    writer.write_all(bytes).await?;
    writer.shutdown().await?;
    // Close before renaming (required on Windows).
    drop(writer);
    handle.commit().await.map_err(io::Error::other)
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
        assert_eq!(reqs[0].source.index(), 1);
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

    /// A flavor the OS clipboard write can't render (here `image/svg+xml`, which
    /// passes the wire allow-list but has no `apply_all` arm) is dropped at
    /// collection time — never pulled, never stranding the item. The applicable
    /// flavor still applies.
    #[tokio::test]
    async fn unsupported_flavor_dropped_not_stranded() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                5,
                vec![
                    inline_rep(0, MIME_TEXT_PLAIN, b"hi"),
                    streamed_rep(1, "image/svg+xml", 100),
                ],
            ))
            .await;
        assert!(reqs.is_empty(), "the unwritable svg flavor is not pulled");
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].mime, MIME_TEXT_PLAIN);
    }

    /// An item whose only flavor is unwritable collects nothing and applies
    /// nothing (rather than pulling a doomed stream or emitting an empty `set`).
    #[tokio::test]
    async fn unwritable_only_offer_collects_nothing() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(6, vec![inline_rep(0, "image/svg+xml", b"<svg/>")]))
            .await;
        assert!(reqs.is_empty());
        assert!(sink.writes().is_empty());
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

    // ─── Files ───────────────────────────────────────────────────────────────

    /// Scratch directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("tinypipe-clip-{}-{tag}-{seq}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file_rep(index: u32, name: &str, size: u64) -> WireRep {
        WireRep {
            index,
            file_name: Some(name.to_string()),
            mime: "application/octet-stream".to_string(),
            size,
            compression: Compression::None as i32,
            inline: None,
        }
    }

    /// Remove just one clipboard item's directory. Tests share the per-process
    /// root, so clearing the whole root here would delete a concurrently
    /// running test's files.
    async fn clean_item_dir(clipboard_id: u32) {
        let _ =
            tokio::fs::remove_dir_all(clipboard_files_root().join(clipboard_id.to_string())).await;
    }

    fn clipboard_peer() -> PeerCapabilities {
        PeerCapabilities {
            compressions: ALL.to_vec(),
            features: vec![tinypipe_protocol::v1::Feature::ClipboardV1],
        }
    }

    fn offer_of(env: &Envelope) -> &ClipboardOffer {
        match env.message.as_ref().unwrap() {
            envelope::Message::ClipboardOffer(o) => o,
            other => panic!("expected a ClipboardOffer, got {other:?}"),
        }
    }

    /// A copied file is announced by name + size with no `inline` — never read
    /// into memory — and its pull is served straight from disk.
    #[tokio::test]
    async fn local_file_is_announced_by_name_and_streamed_from_disk() {
        let src = TempDir::new("outfile");
        let path = src.path().join("notes.txt");
        tokio::fs::write(&path, b"file body").await.unwrap();

        let (mut driver, _sink) = driver_with_sink();
        driver.set_peer(clipboard_peer());
        let env = driver
            .build_offer(vec![LocalFlavor::File(path.clone())])
            .await
            .expect("an offer for the copied file");

        let offer = offer_of(&env);
        assert_eq!(offer.payload.as_ref().unwrap().representations.len(), 1);
        let rep = &offer.payload.as_ref().unwrap().representations[0];
        assert_eq!(rep.file_name.as_deref(), Some("notes.txt"));
        assert_eq!(rep.size, 9);
        assert_eq!(rep.mime, "text/plain");
        assert!(rep.inline.is_none(), "files must stream, never inline");

        // The pull is served from the path, with the compression the offer
        // declared (so the streaming task compresses on the fly).
        let outcome = driver.handle_stream_open(StreamOpen {
            stream_id: 5,
            source: Some(stream_open::Source::ClipboardItem(
                stream_open::ClipboardItem {
                    clipboard_id: offer.clipboard_id,
                    index: rep.index,
                },
            )),
        });
        match outcome {
            StreamOpenOutcome::Spawn {
                stream_id,
                source: Source::File(p),
                compression,
                label,
            } => {
                assert_eq!(label, "notes.txt", "progress is labelled by file name");
                assert_eq!(stream_id, 5);
                assert_eq!(p, path);
                assert_eq!(compression as i32, rep.compression);
            }
            _ => panic!("expected a file stream to be spawned"),
        }
    }

    /// Directories and vanished paths are skipped rather than announced as
    /// files we could never stream.
    #[tokio::test]
    async fn directories_and_missing_paths_are_not_announced() {
        let src = TempDir::new("skip");
        let subdir = src.path().join("a-folder");
        tokio::fs::create_dir(&subdir).await.unwrap();

        let (mut driver, _sink) = driver_with_sink();
        driver.set_peer(clipboard_peer());
        let env = driver
            .build_offer(vec![
                LocalFlavor::File(subdir),
                LocalFlavor::File(src.path().join("not-here.txt")),
            ])
            .await;
        assert!(env.is_none(), "nothing announceable → no offer at all");
    }

    /// An inbound file is pulled to disk and then handed to the OS clipboard as
    /// a `text/uri-list` flavor pointing at where it actually landed.
    #[tokio::test]
    async fn inbound_file_lands_on_disk_and_applies_as_uri_list() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(1, vec![file_rep(0, "received.bin", 4)]))
            .await;

        assert_eq!(reqs.len(), 1, "the file is a pull request");
        let req = &reqs[0];
        assert_eq!(req.meta.file_name.as_deref(), Some("received.bin"));
        let PullDest::Dir(dir) = req.dest.clone() else {
            panic!("a file pull lands in a directory")
        };

        // Mirror the session loop: the engine commits the file, then reports it.
        let stream_id = 3;
        let _ = driver.stream_open_for(req, stream_id);
        let landed = dir.join("received.bin");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(&landed, b"data").await.unwrap();
        driver.on_stream_file_complete(stream_id, landed.clone());

        let writes = sink.writes();
        assert_eq!(writes.len(), 1, "one atomic write");
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].mime, MIME_URI_LIST);
        let body = String::from_utf8(writes[0][0].bytes.clone()).unwrap();
        assert!(
            body.contains("received.bin"),
            "uri-list should name the landed file, got {body:?}"
        );
        assert!(body.starts_with("file://"), "uri-list entries are URIs");

        clean_item_dir(1).await;
    }

    /// A file whose name would escape the destination is refused during
    /// collection — never pulled, and it doesn't strand the rest of the item.
    #[tokio::test]
    async fn inbound_unsafe_file_name_is_refused_not_pulled() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                1,
                vec![
                    file_rep(0, "../../etc/passwd", 10),
                    inline_rep(1, MIME_TEXT_PLAIN, b"safe"),
                ],
            ))
            .await;
        assert!(reqs.is_empty(), "the unsafe file must not be pulled");

        // The legitimate flavor still applies.
        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 1);
        assert_eq!(writes[0][0].mime, MIME_TEXT_PLAIN);
    }

    /// A file and a content form in one item land together in a single write:
    /// the file as a uri-list flavor, the text as itself.
    #[tokio::test]
    async fn file_and_content_apply_together_in_one_write() {
        let (mut driver, sink) = driver_with_sink();
        let reqs = driver
            .handle_offer(offer(
                2,
                vec![
                    inline_rep(0, MIME_TEXT_PLAIN, b"caption"),
                    file_rep(1, "photo.png", 3),
                ],
            ))
            .await;
        assert_eq!(reqs.len(), 1, "only the file needs pulling");
        assert!(sink.writes().is_empty(), "nothing applied while pending");

        let PullDest::Dir(dir) = reqs[0].dest.clone() else {
            panic!("a file pull lands in a directory")
        };
        let stream_id = 11;
        let _ = driver.stream_open_for(&reqs[0], stream_id);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let landed = dir.join("photo.png");
        tokio::fs::write(&landed, b"png").await.unwrap();
        driver.on_stream_file_complete(stream_id, landed);

        let writes = sink.writes();
        assert_eq!(writes.len(), 1, "one atomic write for the whole item");
        assert_eq!(writes[0].len(), 2, "text flavor + uri-list flavor");
        assert!(writes[0].iter().any(|r| r.mime == MIME_TEXT_PLAIN));
        assert!(writes[0].iter().any(|r| r.mime == MIME_URI_LIST));

        clean_item_dir(2).await;
    }

    /// An inlined file (small enough to ride along in the offer) still has to
    /// reach the disk, because the clipboard hands out file references.
    #[tokio::test]
    async fn inlined_file_is_materialized_to_disk() {
        let (mut driver, sink) = driver_with_sink();
        let mut rep = file_rep(0, "tiny.txt", 5);
        rep.inline = Some(b"hello".to_vec());
        let reqs = driver.handle_offer(offer(4, vec![rep])).await;
        assert!(reqs.is_empty(), "an inlined file needs no stream");

        let writes = sink.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0][0].mime, MIME_URI_LIST);
        // Parse with the same function the bridge uses, so this asserts the
        // real `uri_list_for_paths` -> `parse_uri_list` round-trip. Stripping
        // "file://" by hand here would leave "/C:/..." on Windows.
        let paths = crate::clipboard::parse_uri_list(&writes[0][0].bytes).unwrap();
        assert_eq!(paths.len(), 1, "one file was offered");
        assert_eq!(
            tokio::fs::read(&paths[0]).await.unwrap(),
            b"hello",
            "the inlined bytes must be on disk at the advertised path"
        );

        clean_item_dir(4).await;
    }

    /// A file list that echoes what we just wrote is dropped wholesale, so
    /// applying an inbound file item doesn't bounce it back to the peer.
    #[test]
    fn echoed_file_list_is_suppressed() {
        /// Sink that reports the one uri-list body it was armed with.
        struct EchoSink(Vec<u8>);
        impl ClipboardSink for EchoSink {
            fn apply_all(&self, _reps: &[Representation]) -> Result<(), ClipboardError> {
                Ok(())
            }
            fn is_suppressed(&self, mime: &str, bytes: &[u8]) -> bool {
                mime == MIME_URI_LIST && bytes == self.0.as_slice()
            }
        }

        let paths = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let bridge: Arc<dyn ClipboardSink> = Arc::new(EchoSink(uri_list_for_paths(&paths)));
        let driver = ClipDriver::new(bridge);

        let flavors: Vec<LocalFlavor> = paths.iter().cloned().map(LocalFlavor::File).collect();
        assert!(
            driver.filter_suppressed(flavors).is_empty(),
            "our own file write must not be re-offered"
        );

        // A different file list is NOT an echo.
        let other = vec![LocalFlavor::File(PathBuf::from("/tmp/c.txt"))];
        assert_eq!(driver.filter_suppressed(other).len(), 1);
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
