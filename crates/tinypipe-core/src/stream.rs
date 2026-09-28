//! Shared forward-only streaming layer, structured as idiomatic async
//! pipelines. Each transfer runs as its **own task** so they proceed
//! concurrently and a backpressured send never blocks the session's reader:
//!
//! - **Outbound** (peer pulls a representation we hold): `Source(AsyncRead)`
//!   → an [`async_compression`] encoder → fixed-size `StreamData` frames →
//!   the bounded writer channel. The encoder reads from the source on demand,
//!   so a multi-gigabyte source streams in constant memory.
//! - **Inbound** (we pull a representation): frames arrive on a bounded
//!   channel → an [`async_compression`] write-decoder → `Sink(AsyncWrite)`.
//!   On completion the task hands the result back over `completed`.
//!
//! The [`StreamEngine`] is the bookkeeping front-end the session demux loop
//! talks to: it spawns/cancels the per-stream tasks and routes inbound frames
//! by `stream_id`.
//!
//! A [`Source`]/[`Sink`] is either in memory (a clipboard content form) or a
//! file. File transfers never buffer the payload: bytes flow straight between
//! the disk and the codec, so size is bounded by the destination's free space
//! rather than RAM (see [`crate::files`] for the safety rules). The wire
//! protocol is identical either way — a file is just a representation that
//! carries a `file_name`.

use std::collections::HashMap;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_compression::tokio::bufread::{BrotliEncoder, DeflateEncoder, ZstdEncoder};
use async_compression::tokio::write::{BrotliDecoder, DeflateDecoder, ZstdDecoder};
use async_compression::Level;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use tinypipe_protocol::codec;
use tinypipe_protocol::v1::{
    envelope, stream_close, stream_open, Compression, Envelope, StreamCancel, StreamClose,
    StreamData, StreamOpen,
};

use crate::files;
use crate::progress::{Direction, Transfers};

/// Target bytes of compressed payload per `StreamData` frame. The encoded
/// envelope adds ~20 bytes of protobuf framing, leaving a comfortable margin
/// under the relay's 64 KiB cap. (A read may return fewer; that's fine.)
pub const CHUNK_BYTES: usize = 63 * 1024;
/// Bounded inbound-frame queue per stream — the reader blocks forwarding here
/// when a slow sink falls behind, which is the backpressure signal.
const INBOUND_QUEUE: usize = 8;
/// Absolute ceiling on a single in-memory (clipboard content form) inbound
/// representation, independent of the peer-declared `size`. The streaming sink
/// enforces the declared `size` incrementally, but a hostile/buggy peer can
/// declare an arbitrary `size`; this caps the actual RAM a decode can consume
/// regardless. It does NOT apply to files — those stream to disk, bounded by
/// [`crate::files::MAX_FILE_BYTES`] and a free-space preflight instead.
pub const MAX_INBOUND_MEM_BYTES: usize = 256 * 1024 * 1024;
/// Brotli encode quality (0–11). The library default is 11 — the slowest,
/// maximum-ratio setting; fine for a few KiB of clipboard text but far too slow
/// for a multi-gigabyte stream (q11 runs around ~1 MB/s). 5 is the balanced
/// point: it still beats DEFLATE's ratio comfortably while staying fast enough
/// for large transfers. Decode speed is quality-independent.
const BROTLI_QUALITY: i32 = 5;

#[derive(Error, Debug)]
pub enum StreamError {
    #[error("unsupported compression {0:?}")]
    UnsupportedCompression(Compression),
}

/// Per-representation metadata carried with a stream so the receiver can place
/// the bytes once it completes. Feature-agnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemMeta {
    pub mime: String,
    /// `Some` ⇒ a file; `None` ⇒ a content form.
    pub file_name: Option<String>,
}

/// The terminal report for an inbound stream — emitted on success AND on
/// failure, so the consumer can stop waiting on a stream that died. `stream_id`
/// is the receiver-side id from [`StreamEngine::open_inbound`], used to route
/// the result back to whatever pulled it (e.g. a clipboard slot).
///
/// On `success`, exactly one of `bytes` / `path` is set: `bytes` for an
/// in-memory sink (a clipboard content form), `path` for a file sink (the
/// committed file's final location, which may differ from the offered
/// `file_name` if that name was taken). On failure (`success == false`) — a
/// decode error, the declared-size cap, a non-success `StreamClose`, or
/// cancellation — both are `None` and any partial file has been removed.
#[derive(Debug)]
pub struct Completed {
    pub stream_id: u32,
    pub meta: ItemMeta,
    pub bytes: Option<Vec<u8>>,
    pub path: Option<PathBuf>,
    pub success: bool,
}

/// Which offer, and which representation within it, a pull refers to. Becomes
/// `StreamOpen.source` on the wire — the seam where a per-feature reference
/// meets the shared streaming machinery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PullSource {
    Clipboard { clipboard_id: u32, index: u32 },
    Drag { drag_id: u32, index: u32 },
}

impl PullSource {
    /// The peer's handle for this representation within its offer.
    pub fn index(&self) -> u32 {
        match self {
            Self::Clipboard { index, .. } | Self::Drag { index, .. } => *index,
        }
    }

    /// Build the `StreamOpen` that asks the peer to start sending it.
    pub fn stream_open(&self, stream_id: u32) -> Envelope {
        let source = match *self {
            Self::Clipboard {
                clipboard_id,
                index,
            } => stream_open::Source::ClipboardItem(stream_open::ClipboardItem {
                clipboard_id,
                index,
            }),
            Self::Drag { drag_id, index } => {
                stream_open::Source::DragItem(stream_open::DragItem { drag_id, index })
            }
        };
        codec::envelope_with(envelope::Message::StreamOpen(StreamOpen {
            stream_id,
            source: Some(source),
        }))
    }
}

/// A representation the peer offered that we've decided to pull. Feature
/// adapters produce these; the session loop turns each into a
/// [`StreamEngine::open_inbound`] plus the matching `StreamOpen`.
pub struct PullReq {
    pub source: PullSource,
    /// The adapter's own collection position for this representation. Routing
    /// keys on this, never on the peer-supplied index, so a malformed offer
    /// that reuses an index can't strand a slot.
    pub slot: usize,
    pub compression: Compression,
    pub size: u64,
    pub meta: ItemMeta,
    pub dest: PullDest,
}

/// Where a pulled representation should land.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PullDest {
    /// A content form, collected in memory (the clipboard path).
    Mem,
    /// A file, landing in this directory under the offer's `file_name`.
    Dir(PathBuf),
    /// A file, landing at exactly this path because the local OS chose it.
    Exact(PathBuf),
}

impl PullReq {
    /// The sink this pull's bytes belong in.
    pub fn sink(&self) -> Sink {
        match &self.dest {
            PullDest::Mem => Sink::Mem,
            PullDest::Dir(dir) => Sink::File { dir: dir.clone() },
            PullDest::Exact(path) => Sink::FileAt { path: path.clone() },
        }
    }
}

/// Where outbound bytes come from.
pub enum Source {
    Mem(Vec<u8>),
    /// Read from this path, streaming — the file is never loaded into memory.
    File(PathBuf),
}

/// Where inbound bytes go.
pub enum Sink {
    Mem,
    /// Write into `dir` under the (sanitized) [`ItemMeta::file_name`], via a
    /// temp file that is renamed into place only once complete.
    File {
        dir: PathBuf,
    },
    /// Write to exactly this path. Used when the *local* OS picked the
    /// destination — a drag promise names the file the receiving app is waiting
    /// for — so the peer's `file_name` doesn't choose where anything lands.
    FileAt {
        path: PathBuf,
    },
}

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// In-memory `AsyncWrite` whose bytes the owning task reads back via the shared
/// handle (avoids needing `into_inner` on a boxed decoder). It enforces a hard
/// byte `cap` *incrementally*: a write that would push the buffer past `cap`
/// fails immediately, so a decompression bomb can never materialize beyond the
/// cap (the decoder's `write_all` aborts mid-frame rather than after).
struct MemSink {
    buf: Arc<Mutex<Vec<u8>>>,
    cap: usize,
}

impl MemSink {
    fn new(buf: Arc<Mutex<Vec<u8>>>, cap: usize) -> Self {
        Self { buf, cap }
    }
}

impl AsyncWrite for MemSink {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let mut v = me.buf.lock().unwrap();
        if v.len() + buf.len() > me.cap {
            return Poll::Ready(Err(io::Error::other(
                "inbound payload exceeds declared size / cap",
            )));
        }
        v.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Open the outbound byte source, reporting its uncompressed length for
/// progress. Opening a file can fail (it may have been moved or deleted between
/// the offer and the pull), so this is fallible and the caller maps the error
/// onto a `StreamClose` status.
///
/// The length comes from the already-open handle, so it describes the file we
/// will actually read.
async fn source_reader(source: Source) -> io::Result<(BoxRead, u64)> {
    Ok(match source {
        Source::Mem(bytes) => {
            let total = bytes.len() as u64;
            (Box::new(Cursor::new(bytes)), total)
        }
        Source::File(path) => {
            let file = tokio::fs::File::open(&path).await?;
            let total = file.metadata().await.map(|m| m.len()).unwrap_or(0);
            (Box::new(file), total)
        }
    })
}

/// Wraps a source to count the bytes read out of it. Sits *below* the encoder,
/// so the count is uncompressed — which is what a progress bar should show,
/// rather than however well the codec happened to do.
struct CountingReader {
    inner: BoxRead,
    read: Arc<AtomicU64>,
}

impl AsyncRead for CountingReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut me.inner).poll_read(cx, buf);
        if matches!(r, Poll::Ready(Ok(()))) {
            let grew = buf.filled().len().saturating_sub(before);
            me.read.fetch_add(grew as u64, Ordering::Relaxed);
        }
        r
    }
}

/// Build the read side: source bytes → compressed bytes.
fn encode_reader(compression: Compression, source: BoxRead) -> Result<BoxRead, StreamError> {
    Ok(match compression {
        Compression::None => source,
        Compression::Deflate => Box::new(DeflateEncoder::new(BufReader::new(source))),
        Compression::Zstd => Box::new(ZstdEncoder::new(BufReader::new(source))),
        Compression::Brotli => Box::new(BrotliEncoder::with_quality(
            BufReader::new(source),
            Level::Precise(BROTLI_QUALITY),
        )),
        other => return Err(StreamError::UnsupportedCompression(other)),
    })
}

/// Build the write side: compressed bytes → decompressed bytes into `sink`.
fn decode_writer(compression: Compression, sink: BoxWrite) -> Result<BoxWrite, StreamError> {
    Ok(match compression {
        Compression::None => sink,
        Compression::Deflate => Box::new(DeflateDecoder::new(sink)),
        Compression::Zstd => Box::new(ZstdDecoder::new(sink)),
        Compression::Brotli => Box::new(BrotliDecoder::new(sink)),
        other => return Err(StreamError::UnsupportedCompression(other)),
    })
}

/// One-shot compress for small inline payloads — a single-pass use of the
/// same async-compression codec the streaming tasks use (no second codepath).
pub async fn compress_oneshot(compression: Compression, raw: &[u8]) -> io::Result<Vec<u8>> {
    let mut enc = encode_reader(compression, Box::new(Cursor::new(raw.to_vec())))
        .map_err(io::Error::other)?;
    let mut out = Vec::new();
    enc.read_to_end(&mut out).await?;
    Ok(out)
}

/// One-shot decompress with an output cap, mirroring [`compress_oneshot`]. The
/// cap is enforced *incrementally* by the sink (clamped to
/// [`MAX_INBOUND_MEM_BYTES`]), so a bomb can't fully expand in RAM before the
/// check — `write_all` errors as soon as the output would exceed the cap.
pub async fn decompress_oneshot(
    compression: Compression,
    encoded: &[u8],
    cap: usize,
) -> io::Result<Vec<u8>> {
    let cap = cap.min(MAX_INBOUND_MEM_BYTES);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut dec = decode_writer(compression, Box::new(MemSink::new(buf.clone(), cap)))
        .map_err(io::Error::other)?;
    dec.write_all(encoded).await?;
    dec.shutdown().await?;
    let out = std::mem::take(&mut *buf.lock().unwrap());
    Ok(out)
}

enum InboundMsg {
    Data(Vec<u8>),
    Close(stream_close::Status),
}

/// Drives the streaming layer for one connection: spawns/cancels per-stream
/// tasks and routes inbound frames. Holds no I/O itself.
pub struct StreamEngine {
    /// Writer channel (to the connection's writer task).
    out_tx: mpsc::Sender<Envelope>,
    /// Completed inbound transfers are reported here for the feature adapter.
    completed_tx: mpsc::Sender<Completed>,
    next_inbound_id: u32,
    /// Streams the peer opened that we send (peer's id → task).
    outbound: HashMap<u32, JoinHandle<()>>,
    /// Streams we opened that the peer sends (our id → frame channel + task).
    inbound: HashMap<u32, InboundHandle>,
    /// Live byte counts, sampled by the UI. Shared with every stream task.
    transfers: Arc<Transfers>,
}

struct InboundHandle {
    tx: mpsc::Sender<InboundMsg>,
    task: JoinHandle<()>,
}

impl StreamEngine {
    pub fn new(
        out_tx: mpsc::Sender<Envelope>,
        completed_tx: mpsc::Sender<Completed>,
        transfers: Arc<Transfers>,
    ) -> Self {
        Self {
            out_tx,
            completed_tx,
            next_inbound_id: 0,
            outbound: HashMap::new(),
            inbound: HashMap::new(),
            transfers,
        }
    }

    /// Abort every in-flight stream — on a fresh `Hello` or disconnect.
    pub fn reset(&mut self) {
        for (_, t) in self.outbound.drain() {
            t.abort();
        }
        for (_, h) in self.inbound.drain() {
            h.task.abort();
        }
        // Every task is gone, so none of them will report its own completion.
        self.transfers.clear();
    }

    // ─── Sender side ────────────────────────────────────────────────────────

    /// Spawn the task that streams `source` (compressed with `compression`)
    /// to the peer under the `stream_id` it chose in its `StreamOpen`.
    ///
    /// Finished tasks are pruned first so the map stays proportional to *active*
    /// streams over a long session. A `stream_id` that's still in flight is NOT
    /// overwritten — that would detach (not abort) the old task and interleave
    /// two byte streams under one id; a duplicate `StreamOpen` is ignored.
    pub fn start_outbound(
        &mut self,
        stream_id: u32,
        source: Source,
        compression: Compression,
        label: String,
    ) {
        self.outbound.retain(|_, t| !t.is_finished());
        if self.outbound.contains_key(&stream_id) {
            warn!(
                stream_id,
                "duplicate StreamOpen for an active outbound stream; ignoring"
            );
            return;
        }
        let out_tx = self.out_tx.clone();
        let task = tokio::spawn(run_outbound(
            stream_id,
            source,
            compression,
            label,
            out_tx,
            self.transfers.clone(),
        ));
        self.outbound.insert(stream_id, task);
    }

    /// The peer aborted a stream we're sending: stop the task, confirm.
    pub fn cancel_outbound(&mut self, stream_id: u32) -> Option<Envelope> {
        if let Some(t) = self.outbound.remove(&stream_id) {
            t.abort();
            self.transfers.finish(stream_id);
            debug!(stream_id, "outbound stream cancelled by peer");
            Some(close(
                stream_id,
                stream_close::Status::StreamStatusCancelled,
            ))
        } else {
            None
        }
    }

    // ─── Receiver side ──────────────────────────────────────────────────────

    /// Allocate a `stream_id`, spawn the inbound task writing into `sink`, and
    /// return the id (the caller builds the feature-specific `StreamOpen`).
    pub fn open_inbound(
        &mut self,
        compression: Compression,
        size: u64,
        meta: ItemMeta,
        sink: Sink,
    ) -> u32 {
        self.next_inbound_id = self.next_inbound_id.wrapping_add(1).max(1);
        let stream_id = self.next_inbound_id;
        let (tx, rx) = mpsc::channel(INBOUND_QUEUE);
        let task = tokio::spawn(run_inbound(
            stream_id,
            compression,
            size,
            meta,
            sink,
            rx,
            self.completed_tx.clone(),
            self.out_tx.clone(),
            self.transfers.clone(),
        ));
        self.inbound.insert(stream_id, InboundHandle { tx, task });
        stream_id
    }

    /// Forward an inbound `StreamData` frame to its task (blocks on the bounded
    /// queue = backpressure).
    pub async fn on_data(&mut self, stream_id: u32, data: Vec<u8>) {
        if let Some(h) = self.inbound.get(&stream_id) {
            if h.tx.send(InboundMsg::Data(data)).await.is_err() {
                self.inbound.remove(&stream_id); // task gone
            }
        }
    }

    /// Forward a `StreamClose` to its task; the task finalizes and (on success)
    /// reports `Completed`. We stop tracking it but let it run to completion.
    pub async fn on_close(&mut self, stream_id: u32, status: stream_close::Status) {
        if let Some(h) = self.inbound.remove(&stream_id) {
            let _ = h.tx.send(InboundMsg::Close(status)).await;
        }
    }

    /// Abort a stream *we* opened — a user cancel, a rejected drop, a cancelled
    /// drag. Aborting the task drops its sink, which unlinks any partial file;
    /// the peer is asked to stop sending so it doesn't stream into the void.
    ///
    /// No `Completed` is reported: the caller already knows this stream is over,
    /// and the task is gone before it could send one.
    pub async fn cancel_inbound(&mut self, stream_id: u32, out_tx: &mpsc::Sender<Envelope>) {
        if let Some(h) = self.inbound.remove(&stream_id) {
            h.task.abort();
            self.transfers.finish(stream_id);
            debug!(stream_id, "inbound stream cancelled locally");
            let _ = out_tx.send(stream_cancel(stream_id)).await;
        }
    }
}

async fn run_outbound(
    stream_id: u32,
    source: Source,
    compression: Compression,
    label: String,
    out_tx: mpsc::Sender<Envelope>,
    transfers: Arc<Transfers>,
) {
    let (reader, total) = match source_reader(source).await {
        Ok(r) => r,
        Err(e) => {
            // A vanished backing file gets its own status so the peer can tell
            // "gone" from "broke while reading".
            let status = if e.kind() == io::ErrorKind::NotFound {
                stream_close::Status::StreamStatusNotFound
            } else {
                stream_close::Status::StreamStatusIoError
            };
            warn!(stream_id, error = %e, ?status, "outbound source unavailable");
            let _ = out_tx.send(close(stream_id, status)).await;
            return;
        }
    };
    // Count below the encoder so progress tracks the payload, not its
    // compressed size.
    let sent = Arc::new(AtomicU64::new(0));
    let counted: BoxRead = Box::new(CountingReader {
        inner: reader,
        read: sent.clone(),
    });
    let mut reader = match encode_reader(compression, counted) {
        Ok(r) => r,
        Err(e) => {
            warn!(stream_id, error = %e, "outbound encoder build failed");
            let _ = out_tx
                .send(close(stream_id, stream_close::Status::StreamStatusError))
                .await;
            return;
        }
    };

    transfers.begin(stream_id, Direction::Outbound, label, total);
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                let _ = out_tx
                    .send(close(stream_id, stream_close::Status::StreamStatusComplete))
                    .await;
                transfers.finish(stream_id);
                debug!(stream_id, "outbound stream complete");
                return;
            }
            Ok(n) => {
                let frame = codec::envelope_with(envelope::Message::StreamData(StreamData {
                    stream_id,
                    data: buf[..n].to_vec(),
                }));
                if out_tx.send(frame).await.is_err() {
                    transfers.finish(stream_id);
                    return; // writer/connection gone
                }
                transfers.advance(stream_id, sent.load(Ordering::Relaxed));
            }
            Err(e) => {
                warn!(stream_id, error = %e, "outbound read failed");
                let _ = out_tx
                    .send(close(stream_id, stream_close::Status::StreamStatusIoError))
                    .await;
                transfers.finish(stream_id);
                return;
            }
        }
    }
}

/// Where a finished inbound stream's bytes get published, and the state needed
/// to do it. Held by the task while the decoder writes into the matching
/// `AsyncWrite`; dropping it without finalizing discards a partial file.
enum Landing {
    /// Buffer shared with the [`MemSink`] inside the decoder.
    Mem(Arc<Mutex<Vec<u8>>>),
    /// Temp file to rename into place once the bytes check out.
    File(files::FileHandle),
}

impl Landing {
    /// Uncompressed bytes written so far — the inbound progress counter.
    fn written(&self) -> u64 {
        match self {
            Self::Mem(buf) => buf.lock().unwrap().len() as u64,
            Self::File(handle) => handle.written(),
        }
    }
}

/// Open the sink for an inbound stream: the `AsyncWrite` the decoder feeds, plus
/// the [`Landing`] that turns a completed stream into its result.
async fn open_landing(meta: &ItemMeta, sink: Sink, size: u64) -> io::Result<(BoxWrite, Landing)> {
    match sink {
        Sink::Mem => {
            // The peer's `size` is untrusted, so clamp it to the absolute RAM
            // ceiling; the sink then enforces the result incrementally.
            let cap = size.min(MAX_INBOUND_MEM_BYTES as u64) as usize;
            let buf = Arc::new(Mutex::new(Vec::new()));
            Ok((Box::new(MemSink::new(buf.clone(), cap)), Landing::Mem(buf)))
        }
        Sink::File { dir } => {
            let name = meta.file_name.as_deref().ok_or_else(|| {
                io::Error::other("file sink for a representation with no file_name")
            })?;
            // No RAM clamp: a file is bounded by the per-file ceiling and the
            // destination's free space, both enforced by `files::create`.
            let (writer, handle) = files::create(&dir, name, size)
                .await
                .map_err(io::Error::other)?;
            Ok((Box::new(writer), Landing::File(handle)))
        }
        Sink::FileAt { path } => {
            let (writer, handle) = files::create_at(&path, size)
                .await
                .map_err(io::Error::other)?;
            Ok((Box::new(writer), Landing::File(handle)))
        }
    }
}

/// Publish a cleanly-closed stream: verify the decoded length matches the
/// declared `size`, then take the buffer / rename the temp file into place.
/// `None` means the transfer failed at this last step — dropping a `File`
/// landing here removes the partial file.
async fn finalize(
    stream_id: u32,
    landing: Landing,
    size: u64,
) -> Option<(Option<Vec<u8>>, Option<PathBuf>)> {
    match landing {
        Landing::Mem(buf) => {
            let bytes = std::mem::take(&mut *buf.lock().unwrap());
            // The sink already rejects over-runs, so this catches a truncated
            // stream the sender wrongly marked COMPLETE.
            if bytes.len() as u64 != size {
                warn!(
                    stream_id,
                    got = bytes.len(),
                    size,
                    "inbound length != declared size; dropping"
                );
                return None;
            }
            Some((Some(bytes), None))
        }
        Landing::File(handle) => {
            let written = handle.written();
            if written != size {
                warn!(
                    stream_id,
                    got = written,
                    size,
                    "inbound file length != declared size; discarding"
                );
                return None;
            }
            match handle.commit().await {
                Ok(path) => Some((None, Some(path))),
                Err(e) => {
                    warn!(stream_id, error = %e, "committing inbound file failed");
                    None
                }
            }
        }
    }
}

// A private per-task spawn entrypoint; the parameters are the task's captured
// state, not a public API surface worth bundling into a struct.
#[allow(clippy::too_many_arguments)]
async fn run_inbound(
    stream_id: u32,
    compression: Compression,
    size: u64,
    meta: ItemMeta,
    sink: Sink,
    mut rx: mpsc::Receiver<InboundMsg>,
    completed_tx: mpsc::Sender<Completed>,
    out_tx: mpsc::Sender<Envelope>,
    transfers: Arc<Transfers>,
) {
    // A file sink can fail before a single byte arrives (unsafe name, absurd
    // size, no free space). Tell the sender to stop rather than let it stream a
    // whole file into the void.
    let (writer, landing) = match open_landing(&meta, sink, size).await {
        Ok(v) => v,
        Err(e) => {
            warn!(stream_id, error = %e, "inbound sink unavailable; cancelling");
            let _ = out_tx.send(stream_cancel(stream_id)).await;
            let _ = completed_tx
                .send(Completed {
                    stream_id,
                    meta,
                    bytes: None,
                    path: None,
                    success: false,
                })
                .await;
            return;
        }
    };

    // Label the transfer with whatever identifies it to a person: a file by
    // name, a content form by its type.
    let label = meta.file_name.clone().unwrap_or_else(|| meta.mime.clone());
    transfers.begin(stream_id, Direction::Inbound, label, size);

    // `run_inbound_inner` owns the decoder, so by the time it returns the sink
    // (and any file it holds open) is closed — which the rename in `finalize`
    // requires on Windows.
    let outcome = if run_inbound_inner(
        stream_id,
        compression,
        writer,
        &landing,
        &mut rx,
        &out_tx,
        &transfers,
    )
    .await
    .is_ok()
    {
        finalize(stream_id, landing, size).await
    } else {
        // Dropping the landing unlinks a partial file.
        drop(landing);
        None
    };

    // Always report a terminal outcome so the receiver never waits forever on a
    // stream that errored or was closed without success.
    let (success, bytes, path) = match outcome {
        Some((bytes, path)) => (true, bytes, path),
        None => (false, None, None),
    };
    transfers.finish(stream_id);
    let _ = completed_tx
        .send(Completed {
            stream_id,
            meta,
            bytes,
            path,
            success,
        })
        .await;
}

/// Decode inbound frames into the sink until the stream closes. `Ok(())` on a
/// clean `Complete` close; `Err(())` on any failure — decoder build, decode/write
/// error, the sink's cap, a non-success close, or the frame channel closing
/// early (cancellation). Failures while the sender is still streaming also send
/// a `StreamCancel` so it stops pushing into the void.
///
/// Owns the decoder for its whole lifetime, so returning closes the sink — the
/// caller can then safely rename a completed file into place.
#[allow(clippy::too_many_arguments)]
async fn run_inbound_inner(
    stream_id: u32,
    compression: Compression,
    writer: BoxWrite,
    landing: &Landing,
    rx: &mut mpsc::Receiver<InboundMsg>,
    out_tx: &mpsc::Sender<Envelope>,
    transfers: &Transfers,
) -> Result<(), ()> {
    let mut decoder = match decode_writer(compression, writer) {
        Ok(d) => d,
        Err(e) => {
            warn!(stream_id, error = %e, "inbound decoder build failed");
            let _ = out_tx.send(stream_cancel(stream_id)).await;
            return Err(());
        }
    };

    while let Some(msg) = rx.recv().await {
        match msg {
            InboundMsg::Data(data) => {
                // A codec error or the sink's cap (zip-bomb / oversize defense)
                // surfaces here. The sender is still streaming, so ask it to
                // stop rather than letting it push a whole source into the void.
                if let Err(e) = decoder.write_all(&data).await {
                    warn!(stream_id, error = %e, "inbound decode/write failed; cancelling");
                    let _ = out_tx.send(stream_cancel(stream_id)).await;
                    return Err(());
                }
                // What the sink has actually accepted, so a decompressing
                // stream reports real progress rather than frame counts.
                transfers.advance(stream_id, landing.written());
            }
            InboundMsg::Close(stream_close::Status::StreamStatusComplete) => {
                if let Err(e) = decoder.shutdown().await {
                    warn!(stream_id, error = %e, "inbound finalize failed; dropping");
                    return Err(());
                }
                debug!(stream_id, "inbound stream complete");
                return Ok(());
            }
            InboundMsg::Close(other) => {
                warn!(stream_id, status = ?other, "inbound stream closed without success");
                return Err(());
            }
        }
    }
    trace!(stream_id, "inbound stream cancelled");
    Err(())
}

fn close(stream_id: u32, status: stream_close::Status) -> Envelope {
    codec::envelope_with(envelope::Message::StreamClose(StreamClose {
        stream_id,
        status: status as i32,
    }))
}

/// Sender → receiver: the pulled representation isn't (or is no longer) on offer.
pub(crate) fn stream_unavailable(stream_id: u32) -> Envelope {
    close(stream_id, stream_close::Status::StreamStatusUnavailable)
}

/// Receiver → sender: abort a stream we opened (cap exceeded, decode error).
fn stream_cancel(stream_id: u32) -> Envelope {
    codec::envelope_with(envelope::Message::StreamCancel(StreamCancel { stream_id }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tinypipe_protocol::v1::envelope::Message;

    fn meta(mime: &str) -> ItemMeta {
        ItemMeta {
            mime: mime.into(),
            file_name: None,
        }
    }

    /// Wire a sender engine to a receiver engine through channels and assert a
    /// representation survives the full task pipeline round-trip per codec.
    async fn roundtrip(compression: Compression, raw: Vec<u8>) {
        // Sender: its out_tx frames are routed into the receiver.
        let (s_out_tx, mut s_out_rx) = mpsc::channel::<Envelope>(8);
        let (s_done_tx, _s_done_rx) = mpsc::channel::<Completed>(1);
        let mut sender = StreamEngine::new(s_out_tx, s_done_tx, Arc::new(Transfers::new()));

        // Receiver: its completed_tx delivers the result.
        let (r_out_tx, mut _r_out_rx) = mpsc::channel::<Envelope>(8);
        let (r_done_tx, mut r_done_rx) = mpsc::channel::<Completed>(1);
        let mut receiver = StreamEngine::new(r_out_tx, r_done_tx, Arc::new(Transfers::new()));

        let stream_id = receiver.open_inbound(
            compression,
            raw.len() as u64,
            meta("application/octet-stream"),
            Sink::Mem,
        );
        sender.start_outbound(
            stream_id,
            Source::Mem(raw.clone()),
            compression,
            "test".into(),
        );

        // Pump the sender's frames into the receiver until the stream closes.
        while let Some(env) = s_out_rx.recv().await {
            match env.message.unwrap() {
                Message::StreamData(d) => {
                    let enc = codec::encode_envelope(&codec::envelope_with(Message::StreamData(
                        d.clone(),
                    )));
                    assert!(enc.len() <= 64 * 1024, "frame exceeds cap: {}", enc.len());
                    receiver.on_data(d.stream_id, d.data).await;
                }
                Message::StreamClose(c) => {
                    let status = stream_close::Status::try_from(c.status).unwrap();
                    receiver.on_close(c.stream_id, status).await;
                    break;
                }
                other => panic!("unexpected outbound envelope: {other:?}"),
            }
        }

        let done = r_done_rx.recv().await.expect("stream completed");
        assert_eq!(
            done.bytes.unwrap(),
            raw,
            "{compression:?} round-trip mismatch"
        );
    }

    #[tokio::test]
    async fn roundtrip_small_all_codecs() {
        for c in [
            Compression::None,
            Compression::Deflate,
            Compression::Zstd,
            Compression::Brotli,
        ] {
            roundtrip(c, b"the quick brown fox".to_vec()).await;
        }
    }

    #[tokio::test]
    async fn roundtrip_large_multiframe_all_codecs() {
        let raw: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        for c in [
            Compression::None,
            Compression::Deflate,
            Compression::Zstd,
            Compression::Brotli,
        ] {
            roundtrip(c, raw.clone()).await;
        }
    }

    #[tokio::test]
    async fn oneshot_roundtrip_all_codecs() {
        // Long enough that DEFLATE/ZSTD actually shrink it.
        let raw = b"the quick brown fox jumps over the lazy dog. ".repeat(64);
        for c in [
            Compression::None,
            Compression::Deflate,
            Compression::Zstd,
            Compression::Brotli,
        ] {
            let enc = compress_oneshot(c, &raw).await.unwrap();
            let back = decompress_oneshot(c, &enc, raw.len()).await.unwrap();
            assert_eq!(back, raw, "{c:?} oneshot round-trip mismatch");
        }
    }

    #[tokio::test]
    async fn oneshot_decompress_enforces_cap() {
        let raw = vec![0u8; 4096];
        for c in [
            Compression::None,
            Compression::Deflate,
            Compression::Zstd,
            Compression::Brotli,
        ] {
            let enc = compress_oneshot(c, &raw).await.unwrap();
            let err = decompress_oneshot(c, &enc, 2048).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "{c:?} should hit the cap");
        }
    }

    #[tokio::test]
    async fn inbound_caps_oversized_stream_and_cancels() {
        use std::time::Duration;
        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));
        // Declared size 100, but the peer streams 300 raw bytes → over cap.
        let id = eng.open_inbound(
            Compression::None,
            100,
            meta("application/octet-stream"),
            Sink::Mem,
        );
        eng.on_data(id, vec![0u8; 300]).await;
        let env = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .expect("cancel arrives within timeout")
            .expect("a cancel envelope");
        match env.message.unwrap() {
            Message::StreamCancel(c) => assert_eq!(c.stream_id, id),
            other => panic!("expected StreamCancel, got {other:?}"),
        }
        // The terminal report still arrives — as a failure, so the consumer
        // can stop waiting on this stream.
        let done = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("failure report arrives within timeout")
            .expect("a Completed report");
        assert_eq!(done.stream_id, id);
        assert!(!done.success, "oversized stream must report failure");
        assert!(done.bytes.is_none());
    }

    #[tokio::test]
    async fn inbound_rejects_truncated_complete() {
        use std::time::Duration;
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));
        let id = eng.open_inbound(
            Compression::None,
            100,
            meta("application/octet-stream"),
            Sink::Mem,
        );
        eng.on_data(id, vec![0u8; 50]).await; // 50 of a declared 100
        eng.on_close(id, stream_close::Status::StreamStatusComplete)
            .await;
        let done = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("failure report arrives within timeout")
            .expect("a Completed report");
        assert!(
            !done.success,
            "truncated stream must report failure, not success"
        );
        assert!(done.bytes.is_none());
    }

    // ─── Progress ───────────────────────────────────────────────────────────

    /// Poll until `f` yields a value, so a test doesn't race the stream task
    /// that publishes progress.
    async fn eventually<T>(mut f: impl FnMut() -> Option<T>) -> T {
        for _ in 0..200 {
            if let Some(v) = f() {
                return v;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("condition never held");
    }

    /// An inbound transfer appears in the progress map while it runs, counts
    /// decoded bytes against the declared total, and leaves once it ends.
    #[tokio::test]
    async fn inbound_progress_is_reported_then_cleared() {
        let transfers = Arc::new(Transfers::new());
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, transfers.clone());

        let total = 300u64;
        let id = eng.open_inbound(Compression::None, total, meta("text/plain"), Sink::Mem);
        eng.on_data(id, vec![7u8; 100]).await;

        let t = transfers.clone();
        let p = eventually(move || {
            t.snapshot()
                .into_iter()
                .find(|p| p.stream_id == id && p.done == 100)
        })
        .await;
        assert_eq!(p.total, total);
        assert_eq!(p.label, "text/plain", "content forms are labelled by MIME");
        assert_eq!(p.direction, Direction::Inbound);
        assert_eq!(p.fraction(), Some(1.0 / 3.0));

        eng.on_data(id, vec![7u8; 200]).await;
        eng.on_close(id, stream_close::Status::StreamStatusComplete)
            .await;
        assert!(done_rx.recv().await.expect("a report").success);

        let t = transfers.clone();
        eventually(move || t.snapshot().is_empty().then_some(())).await;
    }

    /// A file transfer is labelled by file name, and a *compressed* outbound
    /// stream still reports the uncompressed size as its total — a progress bar
    /// should track the payload, not the codec's output.
    #[tokio::test]
    async fn outbound_progress_totals_the_uncompressed_source() {
        let dir = TempDir::new("progress-out");
        let src = dir.path().join("big.bin");
        // Poorly compressible, so the transfer spans several frames.
        let body: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 15) as u8)
            .collect();
        tokio::fs::write(&src, &body).await.unwrap();

        let transfers = Arc::new(Transfers::new());
        // Capacity 1 so the task is still mid-stream while we look.
        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(1);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, transfers.clone());
        eng.start_outbound(
            9,
            Source::File(src),
            Compression::Zstd,
            "big.bin".to_string(),
        );

        // Once a frame is out, the entry exists.
        let _first = out_rx.recv().await.expect("a first frame");
        let t = transfers.clone();
        let p = eventually(move || t.snapshot().into_iter().find(|p| p.stream_id == 9)).await;
        assert_eq!(p.direction, Direction::Outbound);
        assert_eq!(p.label, "big.bin");
        assert_eq!(
            p.total,
            body.len() as u64,
            "total is the file's real size, not its compressed size"
        );
    }

    /// `reset` aborts every task, so it must also drop their progress entries —
    /// no task survives to report its own end.
    #[tokio::test]
    async fn reset_clears_progress() {
        let transfers = Arc::new(Transfers::new());
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, transfers.clone());
        let id = eng.open_inbound(Compression::None, 500, meta("text/plain"), Sink::Mem);
        eng.on_data(id, vec![0u8; 10]).await;

        let t = transfers.clone();
        eventually(move || (!t.snapshot().is_empty()).then_some(())).await;
        eng.reset();
        assert!(transfers.snapshot().is_empty());
    }

    /// The counter sits below the encoder, so it sees source bytes.
    #[tokio::test]
    async fn counting_reader_counts_every_source_byte() {
        let read = Arc::new(AtomicU64::new(0));
        let mut r = CountingReader {
            inner: Box::new(Cursor::new(vec![1u8; 5_000])),
            read: read.clone(),
        };
        let mut sink = Vec::new();
        tokio::io::copy(&mut r, &mut sink).await.unwrap();
        assert_eq!(sink.len(), 5_000);
        assert_eq!(read.load(Ordering::Relaxed), 5_000);
    }

    // ─── File sources and sinks ─────────────────────────────────────────────

    /// Scratch directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "tinypipe-stream-{}-{tag}-{seq}",
                std::process::id()
            ));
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

    fn file_meta(name: &str) -> ItemMeta {
        ItemMeta {
            mime: "application/octet-stream".into(),
            file_name: Some(name.into()),
        }
    }

    /// Pump every frame the sender produces into the receiver, stopping at the
    /// close. Returns the close status the sender reported.
    async fn pump(
        s_out_rx: &mut mpsc::Receiver<Envelope>,
        receiver: &mut StreamEngine,
    ) -> Option<stream_close::Status> {
        while let Some(env) = s_out_rx.recv().await {
            match env.message.unwrap() {
                Message::StreamData(d) => receiver.on_data(d.stream_id, d.data).await,
                Message::StreamClose(c) => {
                    let status = stream_close::Status::try_from(c.status).unwrap();
                    receiver.on_close(c.stream_id, status).await;
                    return Some(status);
                }
                other => panic!("unexpected outbound envelope: {other:?}"),
            }
        }
        None
    }

    /// A file on disk streams to a file on disk, byte-exact, across every codec —
    /// and the payload is large enough to span many frames.
    #[tokio::test]
    async fn roundtrip_file_to_file_all_codecs() {
        let raw: Vec<u8> = (0..250_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
            .collect();
        for c in [
            Compression::None,
            Compression::Deflate,
            Compression::Zstd,
            Compression::Brotli,
        ] {
            let src_dir = TempDir::new("src");
            let dst_dir = TempDir::new("dst");
            let src = src_dir.path().join("payload.bin");
            tokio::fs::write(&src, &raw).await.unwrap();

            let (s_out_tx, mut s_out_rx) = mpsc::channel::<Envelope>(8);
            let (s_done_tx, _s_done_rx) = mpsc::channel::<Completed>(1);
            let mut sender = StreamEngine::new(s_out_tx, s_done_tx, Arc::new(Transfers::new()));
            let (r_out_tx, _r_out_rx) = mpsc::channel::<Envelope>(8);
            let (r_done_tx, mut r_done_rx) = mpsc::channel::<Completed>(1);
            let mut receiver = StreamEngine::new(r_out_tx, r_done_tx, Arc::new(Transfers::new()));

            let id = receiver.open_inbound(
                c,
                raw.len() as u64,
                file_meta("payload.bin"),
                Sink::File {
                    dir: dst_dir.path().to_path_buf(),
                },
            );
            sender.start_outbound(id, Source::File(src.clone()), c, "test".into());
            pump(&mut s_out_rx, &mut receiver).await;

            let done = r_done_rx.recv().await.expect("a terminal report");
            assert!(done.success, "{c:?} file transfer should succeed");
            assert!(done.bytes.is_none(), "{c:?} file sink returns no bytes");
            let landed = done.path.expect("a committed path");
            assert_eq!(landed, dst_dir.path().join("payload.bin"));
            assert_eq!(
                tokio::fs::read(&landed).await.unwrap(),
                raw,
                "{c:?} file round-trip mismatch"
            );
        }
    }

    /// The promise path: bytes land at exactly the path the local OS named, with
    /// no renaming and no collision suffix — the receiving app is waiting for a
    /// file at precisely that path.
    #[tokio::test]
    async fn exact_path_sink_lands_where_the_os_asked() {
        let dst = TempDir::new("exact");
        // Deliberately unlike the offered file_name: the OS chose this.
        let target = dst.path().join("chosen-by-finder.bin");
        let body: Vec<u8> = (0..120_000u32).map(|i| (i % 97) as u8).collect();

        let (s_out_tx, mut s_out_rx) = mpsc::channel::<Envelope>(8);
        let (s_done_tx, _s) = mpsc::channel::<Completed>(1);
        let mut sender = StreamEngine::new(s_out_tx, s_done_tx, Arc::new(Transfers::new()));
        let (r_out_tx, _r) = mpsc::channel::<Envelope>(8);
        let (r_done_tx, mut r_done_rx) = mpsc::channel::<Completed>(1);
        let mut receiver = StreamEngine::new(r_out_tx, r_done_tx, Arc::new(Transfers::new()));

        let id = receiver.open_inbound(
            Compression::Zstd,
            body.len() as u64,
            file_meta("offered-name.bin"),
            Sink::FileAt {
                path: target.clone(),
            },
        );
        sender.start_outbound(
            id,
            Source::Mem(body.clone()),
            Compression::Zstd,
            "offered-name.bin".into(),
        );
        pump(&mut s_out_rx, &mut receiver).await;

        let done = r_done_rx.recv().await.expect("a terminal report");
        assert!(done.success);
        assert_eq!(done.path.as_ref(), Some(&target), "landed at the OS's path");
        assert_eq!(tokio::fs::read(&target).await.unwrap(), body);
        // The offered name must not appear — only the path we were told.
        assert!(!dst.path().join("offered-name.bin").exists());
    }

    /// A promise transfer that fails publishes nothing at the OS's path, so the
    /// receiving app never sees a truncated file it believes is complete.
    #[tokio::test]
    async fn failed_exact_path_transfer_publishes_nothing() {
        use std::time::Duration;
        let dst = TempDir::new("exact-fail");
        let target = dst.path().join("never.bin");
        let (out_tx, _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));

        let id = eng.open_inbound(
            Compression::None,
            500, // declared
            file_meta("never.bin"),
            Sink::FileAt {
                path: target.clone(),
            },
        );
        eng.on_data(id, vec![1u8; 100]).await; // short
        eng.on_close(id, stream_close::Status::StreamStatusComplete)
            .await;

        let done = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("a report")
            .expect("a Completed");
        assert!(!done.success);
        assert!(!target.exists(), "no partial file at the promised path");
        let mut entries = tokio::fs::read_dir(dst.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none(), "no debris");
    }

    /// A peer-supplied name that escapes the destination is refused before any
    /// byte is written: the sender is cancelled and nothing lands on disk.
    #[tokio::test]
    async fn inbound_file_rejects_unsafe_name_and_cancels() {
        use std::time::Duration;
        let dst = TempDir::new("unsafe");
        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));

        let id = eng.open_inbound(
            Compression::None,
            4,
            file_meta("../escape.txt"),
            Sink::File {
                dir: dst.path().to_path_buf(),
            },
        );

        let env = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .expect("a cancel arrives")
            .expect("an envelope");
        match env.message.unwrap() {
            Message::StreamCancel(c) => assert_eq!(c.stream_id, id),
            other => panic!("expected StreamCancel, got {other:?}"),
        }
        let done = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("a failure report arrives")
            .expect("a Completed report");
        assert!(!done.success);
        assert!(done.path.is_none());
        // Neither the escape target nor any debris in the destination.
        let mut entries = tokio::fs::read_dir(dst.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none(), "no debris");
    }

    /// A truncated file transfer the sender wrongly marks COMPLETE must not
    /// publish a partial file.
    #[tokio::test]
    async fn inbound_file_discards_truncated_transfer() {
        use std::time::Duration;
        let dst = TempDir::new("truncated");
        let (out_tx, _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, mut done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));

        let id = eng.open_inbound(
            Compression::None,
            100, // declared
            file_meta("short.bin"),
            Sink::File {
                dir: dst.path().to_path_buf(),
            },
        );
        eng.on_data(id, vec![7u8; 40]).await; // only 40 arrive
        eng.on_close(id, stream_close::Status::StreamStatusComplete)
            .await;

        let done = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("a report arrives")
            .expect("a Completed report");
        assert!(!done.success, "a truncated file must fail");
        assert!(done.path.is_none());
        assert!(
            !dst.path().join("short.bin").exists(),
            "no partial file published"
        );
        // The temp file is unlinked too.
        let mut entries = tokio::fs::read_dir(dst.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none(), "no debris");
    }

    /// A file that vanished between the offer and the pull closes the stream with
    /// NOT_FOUND, distinct from a mid-read I/O failure.
    #[tokio::test]
    async fn outbound_missing_file_reports_not_found() {
        use std::time::Duration;
        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));
        eng.start_outbound(
            3,
            Source::File(std::env::temp_dir().join("tinypipe-definitely-not-here.bin")),
            Compression::None,
            "missing.bin".into(),
        );
        let env = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .expect("a close arrives")
            .expect("an envelope");
        match env.message.unwrap() {
            Message::StreamClose(c) => {
                assert_eq!(c.stream_id, 3);
                assert_eq!(c.status, stream_close::Status::StreamStatusNotFound as i32);
            }
            other => panic!("expected StreamClose, got {other:?}"),
        }
    }

    /// Aborting an in-flight file transfer (a superseded offer / disconnect →
    /// `reset`) leaves no partial file behind.
    #[tokio::test]
    async fn reset_cleans_up_partial_inbound_file() {
        let dst = TempDir::new("reset");
        let (out_tx, _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));

        let id = eng.open_inbound(
            Compression::None,
            1_000,
            file_meta("aborted.bin"),
            Sink::File {
                dir: dst.path().to_path_buf(),
            },
        );
        eng.on_data(id, vec![1u8; 100]).await;
        eng.reset(); // aborts the task mid-transfer

        // Let the aborted task's drop glue run.
        tokio::task::yield_now().await;
        for _ in 0..50 {
            let mut entries = tokio::fs::read_dir(dst.path()).await.unwrap();
            if entries.next_entry().await.unwrap().is_none() {
                return; // cleaned up
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("aborted transfer left a partial file behind");
    }

    #[tokio::test]
    async fn duplicate_outbound_stream_id_ignored() {
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(64);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));
        eng.start_outbound(
            5,
            Source::Mem(vec![0u8; 200_000]),
            Compression::None,
            "a".into(),
        );
        eng.start_outbound(
            5,
            Source::Mem(vec![1u8; 200_000]),
            Compression::None,
            "b".into(),
        );
        assert_eq!(
            eng.outbound.len(),
            1,
            "duplicate stream_id must not spawn a second task"
        );
    }

    #[tokio::test]
    async fn cancel_outbound_emits_cancelled_close() {
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(8);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx, Arc::new(Transfers::new()));
        eng.start_outbound(
            7,
            Source::Mem(vec![0u8; 200_000]),
            Compression::None,
            "c".into(),
        );
        let env = eng.cancel_outbound(7).expect("cancel emits a close");
        match env.message.unwrap() {
            Message::StreamClose(c) => {
                assert_eq!(c.stream_id, 7);
                assert_eq!(c.status, stream_close::Status::StreamStatusCancelled as i32);
            }
            other => panic!("expected StreamClose, got {other:?}"),
        }
    }
}
