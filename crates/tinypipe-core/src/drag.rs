//! Drag-and-drop planner for `FEATURE_DRAG_V1`.
//!
//! Like [`crate::clip`], this is a **control plane**: it decides what to pull
//! and where to put it, and the shared [`crate::stream`] engine moves the bytes.
//! It owns no streams and no tasks.
//!
//! ## What this phase implements
//!
//! Folder delivery for a drag that originates on the *client* and is dropped on
//! the target — the operator drags a file out of their own desktop and onto the
//! remote screen. tinypipe is the **proxy**: it receives the offer and lands the
//! files. The reverse direction (capturing a drag out of a target app) and
//! landing files exactly where they were dropped both need per-platform drag
//! windows, which is the next phase; until then a `StreamOpen` for a drag we
//! never announced is answered `UNAVAILABLE`.
//!
//! ## Lifecycle
//!
//! ```text
//! DragOffer{drag_id}          → recorded; NO bytes flow (a drag is lazy)
//! DragEnd{drag_id, DROPPED}   → needs a destination → pull the files into it
//! DragEnd{drag_id, CANCELLED} → forget it; abort anything in flight
//! ```
//!
//! Drags are **concurrent**, not superseding: several can be live at once, each
//! ended by its own `DragEnd`.
//!
//! ## Destination brokering
//!
//! Core deliberately does not choose the destination directory, and does not
//! prompt: a headless target has nowhere to show a dialog, and the "ask once
//! then remember" policy differs per platform. Instead a dropped drag surfaces
//! as [`PendingDrop`] on `AgentStateView.pending_destination`, and the platform
//! layer answers with `Agent::set_file_destination` (mirroring how pairing
//! surfaces a token prompt). Everything about *where* files go — prompt,
//! remembered folder, "don't ask again" — lives in the platform layer.

use std::collections::BTreeMap;
use std::path::PathBuf;

use thiserror::Error;
use tracing::{debug, info, trace, warn};

use tinypipe_protocol::codec;
use tinypipe_protocol::v1::{
    drag_end, stream_close, stream_open, Compression, DragEnd, DragOffer, Envelope, Feature,
    StreamClose, StreamOpen,
};

use crate::files;
use crate::stream::{ItemMeta, PullReq, PullSource};
use crate::transport::PeerCapabilities;

/// Most drops that may sit waiting for a destination at once. A peer that opens
/// drags faster than the platform answers them (or a headless agent where
/// nothing ever answers) can't grow this state without bound.
const MAX_AWAITING_DROPS: usize = 8;

/// Most files one drag may carry. A drop of a whole directory tree would arrive
/// as an enormous representation list; refuse rather than fan out that far.
const MAX_FILES_PER_DRAG: usize = 256;

#[derive(Error, Debug)]
pub enum DragError {
    #[error("no drag {0} is waiting for a destination")]
    UnknownDrag(u32),
    #[error("destination is not a usable directory: {0}")]
    BadDestination(String),
}

/// A dropped drag whose files are waiting on a destination directory.
///
/// Handed to the platform layer so it can prompt (or apply a remembered choice)
/// with enough detail to describe the drop: "Save 3 files (12.4 MB) to…".
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingDrop {
    pub drag_id: u32,
    /// The files' names, in offer order — already sanitized, so they are safe
    /// to display.
    pub file_names: Vec<String>,
    /// Total uncompressed bytes across those files.
    pub total_bytes: u64,
}

/// One file a drag announced.
struct DragFile {
    /// The peer's handle for this representation, echoed back in `StreamOpen`.
    index: u32,
    name: String,
    mime: String,
    size: u64,
    compression: Compression,
}

/// How far along one announced drag is.
enum DragPhase {
    /// Announced; the operator is still dragging. No bytes flow.
    Live,
    /// Dropped, waiting for the platform to name a destination.
    AwaitingDestination,
    /// Pulling into `dir`.
    Receiving {
        dir: PathBuf,
        /// Streams not yet resolved. At zero the drag is done.
        outstanding: usize,
        landed: Vec<PathBuf>,
        failed: usize,
    },
}

struct DragState {
    /// Named representations only, in offer order. A folder target takes the
    /// files; content forms have nowhere to go in a folder drop.
    files: Vec<DragFile>,
    phase: DragPhase,
}

/// What the session should do after a drag message.
pub enum DragEndOutcome {
    /// Nothing to do.
    Nothing,
    /// Ask the platform where this drop's files should go. Always the answer for
    /// a successful drop: core never picks a destination itself, so there is no
    /// "pull immediately" outcome here.
    NeedDestination(PendingDrop),
    /// Cancelled: abort these in-flight inbound streams.
    Cancel(Vec<u32>),
}

pub struct DragDriver {
    peer: Option<PeerCapabilities>,
    /// Live and dropped drags by `drag_id`. A `BTreeMap` because `drag_id` is
    /// monotonic per sender, so iteration order is arrival order — which makes
    /// "the oldest drop still awaiting a destination" well defined.
    drags: BTreeMap<u32, DragState>,
    /// In-flight inbound streams → the drag and file slot each resolves.
    streams: BTreeMap<u32, (u32, usize)>,
}

impl DragDriver {
    pub fn new() -> Self {
        Self {
            peer: None,
            drags: BTreeMap::new(),
            streams: BTreeMap::new(),
        }
    }

    pub fn set_peer(&mut self, caps: PeerCapabilities) {
        self.peer = Some(caps);
    }

    /// Drop all drag state — on a fresh `Hello` and on disconnect. In-flight
    /// streams are torn down by the engine's own `reset`, which also removes any
    /// partial files.
    pub fn reset(&mut self) {
        if !self.drags.is_empty() {
            debug!(drags = self.drags.len(), "dropping drag state");
        }
        self.drags.clear();
        self.streams.clear();
    }

    pub fn peer_supports_drag(&self) -> bool {
        self.peer
            .as_ref()
            .map(|p| p.supports_feature(Feature::DragV1))
            .unwrap_or(false)
    }

    /// The oldest drop still waiting for a destination, for publishing to the
    /// UI. `None` when nothing is waiting.
    pub fn pending_drop(&self) -> Option<PendingDrop> {
        self.drags
            .iter()
            .find(|(_, s)| matches!(s.phase, DragPhase::AwaitingDestination))
            .map(|(id, s)| pending_drop_for(*id, s))
    }

    // ─── Inbound drag messages ──────────────────────────────────────────────

    /// A drag entered the target's screen. Record what it carries; no bytes move
    /// until the operator actually drops it.
    ///
    /// Representations that can't land in a folder are filtered out here rather
    /// than at drop time, so a drag carrying nothing usable is known immediately.
    pub fn handle_offer(&mut self, offer: DragOffer) {
        let drag_id = offer.drag_id;
        if self.drags.contains_key(&drag_id) {
            warn!(drag_id, "duplicate DragOffer for a live drag; ignoring");
            return;
        }
        let payload = offer.payload.unwrap_or_default();
        let mut files = Vec::new();
        for rep in payload.representations {
            let Some(raw_name) = rep.file_name.as_deref() else {
                debug!(
                    mime = %rep.mime,
                    "skipping a drag content form — a folder drop takes only files"
                );
                continue;
            };
            // Same rules the sink enforces, checked now so a doomed transfer is
            // never announced to the user or started.
            let name = match files::sanitize_file_name(raw_name) {
                Ok(n) => n,
                Err(e) => {
                    warn!(name = %raw_name, error = %e, "rejecting unsafe dragged file name");
                    continue;
                }
            };
            let compression =
                Compression::try_from(rep.compression).unwrap_or(Compression::Unspecified);
            if compression == Compression::Unspecified {
                warn!(name = %name, "dropping dragged file with unknown/unset compression");
                continue;
            }
            if files.len() >= MAX_FILES_PER_DRAG {
                warn!(
                    drag_id,
                    max = MAX_FILES_PER_DRAG,
                    "drag carries more files than we accept; ignoring the rest"
                );
                break;
            }
            files.push(DragFile {
                index: rep.index,
                name,
                mime: rep.mime,
                size: rep.size,
                compression,
            });
        }

        if files.is_empty() {
            debug!(drag_id, "drag carries no transferable file; ignoring");
            return;
        }
        debug!(drag_id, files = files.len(), "drag entered the target");
        self.drags.insert(
            drag_id,
            DragState {
                files,
                phase: DragPhase::Live,
            },
        );
    }

    /// The operator released. `DROPPED` means the files should land; `CANCELLED`
    /// means forget the whole thing.
    pub fn handle_end(&mut self, end: DragEnd) -> DragEndOutcome {
        let drag_id = end.drag_id;
        let status = drag_end::Status::try_from(end.status)
            .unwrap_or(drag_end::Status::DragStatusUnspecified);

        if !matches!(status, drag_end::Status::DragStatusDropped) {
            // CANCELLED, or a status we don't recognize — treat anything that
            // isn't an explicit drop as an abort, which is the safe reading.
            if self.drags.remove(&drag_id).is_some() {
                debug!(drag_id, ?status, "drag ended without a drop");
            }
            let orphaned = self.take_streams_of(drag_id);
            return if orphaned.is_empty() {
                DragEndOutcome::Nothing
            } else {
                DragEndOutcome::Cancel(orphaned)
            };
        }

        let Some(state) = self.drags.get_mut(&drag_id) else {
            trace!(drag_id, "DragEnd for an unknown drag; ignoring");
            return DragEndOutcome::Nothing;
        };
        if !matches!(state.phase, DragPhase::Live) {
            warn!(
                drag_id,
                "duplicate DragEnd for a drag already ended; ignoring"
            );
            return DragEndOutcome::Nothing;
        }

        let awaiting = self
            .drags
            .values()
            .filter(|s| matches!(s.phase, DragPhase::AwaitingDestination))
            .count();
        if awaiting >= MAX_AWAITING_DROPS {
            warn!(
                drag_id,
                max = MAX_AWAITING_DROPS,
                "too many drops already waiting for a destination; refusing this one"
            );
            self.drags.remove(&drag_id);
            return DragEndOutcome::Nothing;
        }

        let state = self.drags.get_mut(&drag_id).expect("checked above");
        state.phase = DragPhase::AwaitingDestination;
        let pending = pending_drop_for(drag_id, state);
        info!(
            drag_id,
            files = pending.file_names.len(),
            total_bytes = pending.total_bytes,
            "drop needs a destination"
        );
        DragEndOutcome::NeedDestination(pending)
    }

    /// The platform chose where a dropped drag's files go. Returns the pulls the
    /// session should start.
    pub fn set_destination(
        &mut self,
        drag_id: u32,
        dir: PathBuf,
    ) -> Result<Vec<PullReq>, DragError> {
        if !dir.is_dir() {
            return Err(DragError::BadDestination(dir.display().to_string()));
        }
        let Some(state) = self
            .drags
            .get_mut(&drag_id)
            .filter(|s| matches!(s.phase, DragPhase::AwaitingDestination))
        else {
            return Err(DragError::UnknownDrag(drag_id));
        };

        let reqs: Vec<PullReq> = state
            .files
            .iter()
            .enumerate()
            .map(|(slot, f)| PullReq {
                source: PullSource::Drag {
                    drag_id,
                    index: f.index,
                },
                slot,
                compression: f.compression,
                size: f.size,
                meta: ItemMeta {
                    mime: f.mime.clone(),
                    file_name: Some(f.name.clone()),
                },
                dest_dir: Some(dir.clone()),
            })
            .collect();

        info!(
            drag_id,
            files = reqs.len(),
            dir = %dir.display(),
            "receiving dropped files"
        );
        state.phase = DragPhase::Receiving {
            dir,
            outstanding: reqs.len(),
            landed: Vec::new(),
            failed: 0,
        };
        Ok(reqs)
    }

    /// The platform declined a drop (the user dismissed the prompt). Forgets it
    /// and reports any streams to abort.
    pub fn reject(&mut self, drag_id: u32) -> Vec<u32> {
        if self.drags.remove(&drag_id).is_some() {
            info!(drag_id, "drop rejected");
        }
        self.take_streams_of(drag_id)
    }

    /// Register which drag + file a freshly opened stream resolves, and build the
    /// `StreamOpen` asking the peer to start it.
    pub fn stream_open_for(&mut self, req: &PullReq, stream_id: u32) -> Envelope {
        if let PullSource::Drag { drag_id, .. } = req.source {
            if self.drags.contains_key(&drag_id) {
                self.streams.insert(stream_id, (drag_id, req.slot));
            }
        }
        req.source.stream_open(stream_id)
    }

    /// A dragged file landed on disk.
    pub fn on_stream_file_complete(&mut self, stream_id: u32, path: PathBuf) {
        self.resolve(stream_id, Some(path));
    }

    /// A dragged file's stream failed. The rest of the drop still proceeds — a
    /// partial delivery beats losing every file to one bad transfer.
    pub fn on_stream_failed(&mut self, stream_id: u32) {
        self.resolve(stream_id, None);
    }

    /// The peer wants to pull from a drag *we* announced. We never originate a
    /// drag in this phase (that needs the platform capture work), so there is
    /// nothing to serve.
    pub fn handle_stream_open(&mut self, open: StreamOpen) -> Envelope {
        if let Some(stream_open::Source::DragItem(item)) = open.source {
            trace!(
                drag_id = item.drag_id,
                "peer pulled from a drag we never announced"
            );
        }
        codec::envelope_with(tinypipe_protocol::v1::envelope::Message::StreamClose(
            StreamClose {
                stream_id: open.stream_id,
                status: stream_close::Status::StreamStatusUnavailable as i32,
            },
        ))
    }

    /// Book a resolved stream against its drag and, once every file has
    /// resolved, report the outcome and forget the drag.
    fn resolve(&mut self, stream_id: u32, landed_at: Option<PathBuf>) {
        let Some((drag_id, _slot)) = self.streams.remove(&stream_id) else {
            trace!(stream_id, "stream not tracked by the drag driver; ignoring");
            return;
        };
        let Some(state) = self.drags.get_mut(&drag_id) else {
            return;
        };
        let DragPhase::Receiving {
            dir,
            outstanding,
            landed,
            failed,
        } = &mut state.phase
        else {
            return;
        };

        match landed_at {
            Some(path) => landed.push(path),
            None => *failed += 1,
        }
        *outstanding = outstanding.saturating_sub(1);
        if *outstanding > 0 {
            return;
        }

        let (received, failed, dir) = (landed.len(), *failed, dir.display().to_string());
        if failed == 0 {
            info!(drag_id, files = received, dir = %dir, "drop delivered");
        } else {
            warn!(
                drag_id,
                files = received,
                failed,
                dir = %dir,
                "drop delivered with failures"
            );
        }
        self.drags.remove(&drag_id);
    }

    /// Remove and return the ids of every in-flight stream belonging to `drag_id`.
    fn take_streams_of(&mut self, drag_id: u32) -> Vec<u32> {
        let ids: Vec<u32> = self
            .streams
            .iter()
            .filter(|(_, (d, _))| *d == drag_id)
            .map(|(sid, _)| *sid)
            .collect();
        for id in &ids {
            self.streams.remove(id);
        }
        ids
    }
}

impl Default for DragDriver {
    fn default() -> Self {
        Self::new()
    }
}

fn pending_drop_for(drag_id: u32, state: &DragState) -> PendingDrop {
    PendingDrop {
        drag_id,
        file_names: state.files.iter().map(|f| f.name.clone()).collect(),
        total_bytes: state.files.iter().map(|f| f.size).sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tinypipe_protocol::v1::{Payload, Representation as WireRep};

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

    fn content_rep(index: u32, mime: &str) -> WireRep {
        WireRep {
            index,
            file_name: None,
            mime: mime.to_string(),
            size: 4,
            compression: Compression::None as i32,
            inline: None,
        }
    }

    fn drag_offer(drag_id: u32, representations: Vec<WireRep>) -> DragOffer {
        DragOffer {
            drag_id,
            payload: Some(Payload { representations }),
        }
    }

    fn drag_end(drag_id: u32, status: drag_end::Status) -> DragEnd {
        DragEnd {
            drag_id,
            status: status as i32,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("tinypipe-drag-{}-{tag}-{seq}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A drag moving over the screen must not move any bytes: nothing is pulled
    /// until the operator actually drops.
    #[test]
    fn offer_alone_pulls_nothing() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(1, vec![file_rep(0, "a.txt", 10)]));
        assert!(
            d.pending_drop().is_none(),
            "a live drag needs no destination yet"
        );
    }

    /// Dropping asks for a destination, describing the drop well enough for a
    /// platform prompt.
    #[test]
    fn drop_requests_a_destination_describing_the_files() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            7,
            vec![file_rep(0, "a.txt", 10), file_rep(1, "b.bin", 90)],
        ));
        match d.handle_end(drag_end(7, drag_end::Status::DragStatusDropped)) {
            DragEndOutcome::NeedDestination(p) => {
                assert_eq!(p.drag_id, 7);
                assert_eq!(p.file_names, vec!["a.txt", "b.bin"]);
                assert_eq!(p.total_bytes, 100);
            }
            _ => panic!("a drop must ask for a destination"),
        }
        assert_eq!(d.pending_drop().map(|p| p.drag_id), Some(7));
    }

    /// Naming a destination turns the drop into one pull per file, each targeting
    /// that directory.
    #[test]
    fn destination_produces_one_pull_per_file() {
        let dir = TempDir::new("dest");
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            3,
            vec![file_rep(5, "a.txt", 10), file_rep(9, "b.bin", 20)],
        ));
        d.handle_end(drag_end(3, drag_end::Status::DragStatusDropped));

        let reqs = d.set_destination(3, dir.0.clone()).unwrap();
        assert_eq!(reqs.len(), 2);
        for (i, req) in reqs.iter().enumerate() {
            assert_eq!(req.slot, i);
            assert_eq!(req.dest_dir.as_ref(), Some(&dir.0));
            assert!(req.meta.file_name.is_some(), "each pull is a file");
            assert!(matches!(req.source, PullSource::Drag { drag_id: 3, .. }));
        }
        // The peer's own indices are echoed back, not our slot numbers.
        assert_eq!(reqs[0].source.index(), 5);
        assert_eq!(reqs[1].source.index(), 9);
        // Answered, so it is no longer waiting.
        assert!(d.pending_drop().is_none());
    }

    /// A cancelled drag is forgotten and pulls nothing.
    #[test]
    fn cancelled_drag_is_forgotten() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(2, vec![file_rep(0, "a.txt", 10)]));
        assert!(matches!(
            d.handle_end(drag_end(2, drag_end::Status::DragStatusCancelled)),
            DragEndOutcome::Nothing
        ));
        assert!(d.pending_drop().is_none());
        // A late destination for it is refused rather than starting a transfer.
        let dir = TempDir::new("cancelled");
        assert!(matches!(
            d.set_destination(2, dir.0.clone()),
            Err(DragError::UnknownDrag(2))
        ));
    }

    /// Cancelling mid-transfer reports the in-flight streams so the session can
    /// abort them (which also removes their partial files).
    #[test]
    fn cancel_mid_transfer_reports_streams_to_abort() {
        let dir = TempDir::new("abort");
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            4,
            vec![file_rep(0, "a.txt", 10), file_rep(1, "b.txt", 10)],
        ));
        d.handle_end(drag_end(4, drag_end::Status::DragStatusDropped));
        let reqs = d.set_destination(4, dir.0.clone()).unwrap();
        let _ = d.stream_open_for(&reqs[0], 100);
        let _ = d.stream_open_for(&reqs[1], 101);

        match d.handle_end(drag_end(4, drag_end::Status::DragStatusCancelled)) {
            DragEndOutcome::Cancel(ids) => assert_eq!(ids, vec![100, 101]),
            _ => panic!("a cancel mid-transfer must abort the streams"),
        }
    }

    /// Content forms in a drag are skipped — a folder drop takes files only —
    /// and a drag carrying nothing else is ignored outright.
    #[test]
    fn content_forms_are_skipped_and_file_less_drags_ignored() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            1,
            vec![content_rep(0, "text/plain"), file_rep(1, "keep.txt", 5)],
        ));
        d.handle_end(drag_end(1, drag_end::Status::DragStatusDropped));
        let p = d.pending_drop().expect("the file survives");
        assert_eq!(p.file_names, vec!["keep.txt"]);

        // A drag with only content forms never registers, so its drop is a no-op.
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(2, vec![content_rep(0, "text/plain")]));
        assert!(matches!(
            d.handle_end(drag_end(2, drag_end::Status::DragStatusDropped)),
            DragEndOutcome::Nothing
        ));
    }

    /// An unsafe dragged name is refused at announce time, so it is never shown
    /// to the user nor pulled.
    #[test]
    fn unsafe_dragged_name_is_refused_at_announce() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            1,
            vec![
                file_rep(0, "../../etc/passwd", 10),
                file_rep(1, "ok.txt", 10),
            ],
        ));
        d.handle_end(drag_end(1, drag_end::Status::DragStatusDropped));
        let p = d.pending_drop().unwrap();
        assert_eq!(p.file_names, vec!["ok.txt"]);
    }

    /// The drag is forgotten once every file has resolved, even if some failed —
    /// so state never accumulates and a partial delivery still completes.
    #[test]
    fn drag_completes_when_all_files_resolve() {
        let dir = TempDir::new("complete");
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(
            8,
            vec![file_rep(0, "a.txt", 1), file_rep(1, "b.txt", 1)],
        ));
        d.handle_end(drag_end(8, drag_end::Status::DragStatusDropped));
        let reqs = d.set_destination(8, dir.0.clone()).unwrap();
        let _ = d.stream_open_for(&reqs[0], 10);
        let _ = d.stream_open_for(&reqs[1], 11);

        d.on_stream_file_complete(10, dir.0.join("a.txt"));
        assert!(d.drags.contains_key(&8), "still one file outstanding");
        d.on_stream_failed(11); // the second one fails
        assert!(
            !d.drags.contains_key(&8),
            "a resolved drag is forgotten even with failures"
        );
    }

    /// A destination that isn't a directory is refused rather than being created
    /// implicitly — the platform picked something wrong and should hear about it.
    #[test]
    fn non_directory_destination_is_refused() {
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(1, vec![file_rep(0, "a.txt", 1)]));
        d.handle_end(drag_end(1, drag_end::Status::DragStatusDropped));
        let missing = std::env::temp_dir().join("tinypipe-drag-not-a-dir-xyz");
        assert!(matches!(
            d.set_destination(1, missing),
            Err(DragError::BadDestination(_))
        ));
        // Still waiting, so the platform can offer another directory.
        assert_eq!(d.pending_drop().map(|p| p.drag_id), Some(1));
    }

    /// A flood of unanswered drops is bounded.
    #[test]
    fn awaiting_drops_are_bounded() {
        let mut d = DragDriver::new();
        for id in 1..=(MAX_AWAITING_DROPS as u32 + 3) {
            d.handle_offer(drag_offer(id, vec![file_rep(0, "a.txt", 1)]));
            d.handle_end(drag_end(id, drag_end::Status::DragStatusDropped));
        }
        let awaiting = d
            .drags
            .values()
            .filter(|s| matches!(s.phase, DragPhase::AwaitingDestination))
            .count();
        assert_eq!(awaiting, MAX_AWAITING_DROPS);
    }

    /// We never announce a drag in this phase, so a pull from one is answered
    /// UNAVAILABLE rather than left hanging.
    #[test]
    fn pull_from_an_unannounced_drag_is_unavailable() {
        let mut d = DragDriver::new();
        let env = d.handle_stream_open(StreamOpen {
            stream_id: 12,
            source: Some(stream_open::Source::DragItem(stream_open::DragItem {
                drag_id: 1,
                index: 0,
            })),
        });
        match env.message.unwrap() {
            tinypipe_protocol::v1::envelope::Message::StreamClose(c) => {
                assert_eq!(c.stream_id, 12);
                assert_eq!(
                    c.status,
                    stream_close::Status::StreamStatusUnavailable as i32
                );
            }
            other => panic!("expected StreamClose, got {other:?}"),
        }
    }

    /// The whole receive path, driven exactly as the session loop drives it: a
    /// dropped file is pulled over the real streaming engine and lands in the
    /// chosen directory, byte-exact.
    #[tokio::test]
    async fn dropped_file_transfers_into_the_destination() {
        use crate::progress::Transfers;
        use crate::stream::{Completed, Source, StreamEngine};
        use std::sync::Arc;
        use tinypipe_protocol::v1::envelope::Message;
        use tokio::sync::mpsc;

        let src_dir = TempDir::new("e2e-src");
        let dst_dir = TempDir::new("e2e-dst");
        let src = src_dir.0.join("dropped.bin");
        // Big enough to span several frames and to actually exercise the codec.
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&src, &body).await.unwrap();

        // The peer that announced the drag (it serves the bytes).
        let (s_out_tx, mut s_out_rx) = mpsc::channel::<Envelope>(8);
        let (s_done_tx, _s_done_rx) = mpsc::channel::<Completed>(1);
        let mut sender = StreamEngine::new(s_out_tx, s_done_tx, Arc::new(Transfers::new()));
        // Us: the proxy landing the files.
        let (r_out_tx, mut _r_out_rx) = mpsc::channel::<Envelope>(8);
        let (r_done_tx, mut r_done_rx) = mpsc::channel::<Completed>(1);
        let mut receiver = StreamEngine::new(r_out_tx, r_done_tx, Arc::new(Transfers::new()));

        let mut d = DragDriver::new();
        let mut rep = file_rep(0, "dropped.bin", body.len() as u64);
        rep.compression = Compression::Zstd as i32;
        d.handle_offer(drag_offer(1, vec![rep]));
        assert!(matches!(
            d.handle_end(drag_end(1, drag_end::Status::DragStatusDropped)),
            DragEndOutcome::NeedDestination(_)
        ));

        // The platform answers the prompt.
        let reqs = d.set_destination(1, dst_dir.0.clone()).unwrap();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];

        // Session loop: open the inbound stream, ask the peer for it, and let the
        // peer serve it from disk.
        let stream_id =
            receiver.open_inbound(req.compression, req.size, req.meta.clone(), req.sink());
        let _open = d.stream_open_for(req, stream_id);
        sender.start_outbound(
            stream_id,
            Source::File(src),
            req.compression,
            "dropped.bin".into(),
        );

        while let Some(env) = s_out_rx.recv().await {
            match env.message.unwrap() {
                Message::StreamData(f) => receiver.on_data(f.stream_id, f.data).await,
                Message::StreamClose(c) => {
                    let status = stream_close::Status::try_from(c.status).unwrap();
                    receiver.on_close(c.stream_id, status).await;
                    break;
                }
                other => panic!("unexpected envelope: {other:?}"),
            }
        }

        let done = r_done_rx.recv().await.expect("a terminal report");
        assert!(done.success, "the dropped file should transfer");
        let landed = done.path.clone().expect("a committed path");
        d.on_stream_file_complete(done.stream_id, landed.clone());

        assert_eq!(landed, dst_dir.0.join("dropped.bin"));
        assert_eq!(
            tokio::fs::read(&landed).await.unwrap(),
            body,
            "the delivered file must be byte-exact"
        );
        assert!(
            d.drags.is_empty(),
            "a fully delivered drag is forgotten, not leaked"
        );
        assert!(d.pending_drop().is_none());
    }

    /// A `Hello` reset clears every drag, so a reconnected peer starts clean and
    /// stale drag_ids can't collide with the new peer's.
    #[test]
    fn reset_clears_all_drags() {
        let dir = TempDir::new("reset");
        let mut d = DragDriver::new();
        d.handle_offer(drag_offer(1, vec![file_rep(0, "a.txt", 1)]));
        d.handle_end(drag_end(1, drag_end::Status::DragStatusDropped));
        let reqs = d.set_destination(1, dir.0.clone()).unwrap();
        let _ = d.stream_open_for(&reqs[0], 5);
        d.reset();
        assert!(d.pending_drop().is_none());
        assert!(d.drags.is_empty());
        assert!(d.streams.is_empty());
    }
}
