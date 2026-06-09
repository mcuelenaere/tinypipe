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
//! by `stream_id`. Sources/sinks are in-memory for now (`File` variants land
//! with the file features); the wire protocol is unchanged.

use std::collections::HashMap;
use std::io::{self, Cursor};
use std::pin::Pin;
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
    envelope, stream_close, Compression, Envelope, StreamCancel, StreamClose, StreamData,
};

/// Target bytes of compressed payload per `StreamData` frame. The encoded
/// envelope adds ~20 bytes of protobuf framing, leaving a comfortable margin
/// under the relay's 64 KiB cap. (A read may return fewer; that's fine.)
pub const CHUNK_BYTES: usize = 63 * 1024;
/// Bounded inbound-frame queue per stream — the reader blocks forwarding here
/// when a slow sink falls behind, which is the backpressure signal.
const INBOUND_QUEUE: usize = 8;
/// Absolute ceiling on a single in-memory (clipboard) inbound representation,
/// independent of the peer-declared `size`. The streaming sink enforces the
/// declared `size` incrementally, but a hostile/buggy peer can declare an
/// arbitrary `size`; this caps the actual RAM a decode can consume regardless.
/// Large *file* transfers (Phase 2) stream to disk and will use a free-space
/// budget instead of this RAM cap.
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
/// On `success`: `bytes` is `Some` for an in-memory sink (clipboard) and `None`
/// for a file sink (bytes are on disk). On failure (`success == false`) — a
/// decode error, the declared-size cap, a non-success `StreamClose`, or
/// cancellation — `bytes` is always `None`.
#[derive(Debug)]
pub struct Completed {
    pub stream_id: u32,
    pub meta: ItemMeta,
    pub bytes: Option<Vec<u8>>,
    pub success: bool,
}

/// Where outbound bytes come from. (File arrives with the file features.)
pub enum Source {
    Mem(Vec<u8>),
}

/// Where inbound bytes go. (File arrives with the file features.)
pub enum Sink {
    Mem,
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

fn source_reader(source: Source) -> BoxRead {
    match source {
        Source::Mem(bytes) => Box::new(Cursor::new(bytes)),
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
}

struct InboundHandle {
    tx: mpsc::Sender<InboundMsg>,
    task: JoinHandle<()>,
}

impl StreamEngine {
    pub fn new(out_tx: mpsc::Sender<Envelope>, completed_tx: mpsc::Sender<Completed>) -> Self {
        Self {
            out_tx,
            completed_tx,
            next_inbound_id: 0,
            outbound: HashMap::new(),
            inbound: HashMap::new(),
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
    }

    // ─── Sender side ────────────────────────────────────────────────────────

    /// Spawn the task that streams `source` (compressed with `compression`)
    /// to the peer under the `stream_id` it chose in its `StreamOpen`.
    ///
    /// Finished tasks are pruned first so the map stays proportional to *active*
    /// streams over a long session. A `stream_id` that's still in flight is NOT
    /// overwritten — that would detach (not abort) the old task and interleave
    /// two byte streams under one id; a duplicate `StreamOpen` is ignored.
    pub fn start_outbound(&mut self, stream_id: u32, source: Source, compression: Compression) {
        self.outbound.retain(|_, t| !t.is_finished());
        if self.outbound.contains_key(&stream_id) {
            warn!(
                stream_id,
                "duplicate StreamOpen for an active outbound stream; ignoring"
            );
            return;
        }
        let out_tx = self.out_tx.clone();
        let task = tokio::spawn(run_outbound(stream_id, source, compression, out_tx));
        self.outbound.insert(stream_id, task);
    }

    /// The peer aborted a stream we're sending: stop the task, confirm.
    pub fn cancel_outbound(&mut self, stream_id: u32) -> Option<Envelope> {
        if let Some(t) = self.outbound.remove(&stream_id) {
            t.abort();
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
}

async fn run_outbound(
    stream_id: u32,
    source: Source,
    compression: Compression,
    out_tx: mpsc::Sender<Envelope>,
) {
    let mut reader = match encode_reader(compression, source_reader(source)) {
        Ok(r) => r,
        Err(e) => {
            warn!(stream_id, error = %e, "outbound encoder build failed");
            let _ = out_tx
                .send(close(stream_id, stream_close::Status::StreamStatusError))
                .await;
            return;
        }
    };
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                let _ = out_tx
                    .send(close(stream_id, stream_close::Status::StreamStatusComplete))
                    .await;
                debug!(stream_id, "outbound stream complete");
                return;
            }
            Ok(n) => {
                let frame = codec::envelope_with(envelope::Message::StreamData(StreamData {
                    stream_id,
                    data: buf[..n].to_vec(),
                }));
                if out_tx.send(frame).await.is_err() {
                    return; // writer/connection gone
                }
            }
            Err(e) => {
                warn!(stream_id, error = %e, "outbound read failed");
                let _ = out_tx
                    .send(close(stream_id, stream_close::Status::StreamStatusIoError))
                    .await;
                return;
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
) {
    // Cap the decode at the declared size, clamped to the absolute RAM ceiling
    // (the peer's `size` is untrusted). The sink enforces it incrementally.
    let cap = size.min(MAX_INBOUND_MEM_BYTES as u64) as usize;
    let (writer, result): (BoxWrite, Option<Arc<Mutex<Vec<u8>>>>) = match sink {
        Sink::Mem => {
            let buf = Arc::new(Mutex::new(Vec::new()));
            (Box::new(MemSink::new(buf.clone(), cap)), Some(buf))
        }
    };

    // Always report a terminal outcome so the receiver never waits forever on a
    // stream that errored or was closed without success.
    let (success, bytes) = match run_inbound_inner(
        stream_id,
        compression,
        size,
        writer,
        result,
        &mut rx,
        &out_tx,
    )
    .await
    {
        Ok(bytes) => (true, bytes),
        Err(()) => (false, None),
    };
    let _ = completed_tx
        .send(Completed {
            stream_id,
            meta,
            bytes,
            success,
        })
        .await;
}

/// Decode inbound frames into the sink. `Ok(bytes)` on a clean `Complete`
/// close (`bytes` is `Some` for an in-memory sink); `Err(())` on any failure —
/// decoder build, decode/write error, the sink's cap, a truncated stream, a
/// non-success close, or the frame channel closing early (cancellation).
/// Failures while the sender is still streaming also send a `StreamCancel`
/// so it stops pushing into the void.
async fn run_inbound_inner(
    stream_id: u32,
    compression: Compression,
    size: u64,
    writer: BoxWrite,
    result: Option<Arc<Mutex<Vec<u8>>>>,
    rx: &mut mpsc::Receiver<InboundMsg>,
    out_tx: &mpsc::Sender<Envelope>,
) -> Result<Option<Vec<u8>>, ()> {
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
            }
            InboundMsg::Close(stream_close::Status::StreamStatusComplete) => {
                if let Err(e) = decoder.shutdown().await {
                    warn!(stream_id, error = %e, "inbound finalize failed; dropping");
                    return Err(());
                }
                let bytes = result.map(|b| std::mem::take(&mut *b.lock().unwrap()));
                // Completeness: the decompressed length MUST equal the declared
                // size. The sink already rejects over-runs, so this catches a
                // truncated stream the sender wrongly marked COMPLETE.
                if let Some(b) = &bytes {
                    if b.len() as u64 != size {
                        warn!(
                            stream_id,
                            got = b.len(),
                            size,
                            "inbound length != declared size; dropping"
                        );
                        return Err(());
                    }
                }
                debug!(stream_id, "inbound stream complete");
                return Ok(bytes);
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

/// Receiver → sender: abort a stream we opened (cap exceeded, decode error).
fn stream_cancel(stream_id: u32) -> Envelope {
    codec::envelope_with(envelope::Message::StreamCancel(StreamCancel { stream_id }))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut sender = StreamEngine::new(s_out_tx, s_done_tx);

        // Receiver: its completed_tx delivers the result.
        let (r_out_tx, mut _r_out_rx) = mpsc::channel::<Envelope>(8);
        let (r_done_tx, mut r_done_rx) = mpsc::channel::<Completed>(1);
        let mut receiver = StreamEngine::new(r_out_tx, r_done_tx);

        let stream_id = receiver.open_inbound(
            compression,
            raw.len() as u64,
            meta("application/octet-stream"),
            Sink::Mem,
        );
        sender.start_outbound(stream_id, Source::Mem(raw.clone()), compression);

        // Pump the sender's frames into the receiver until the stream closes.
        while let Some(env) = s_out_rx.recv().await {
            match env.message.unwrap() {
                Message::StreamData(d) => {
                    let enc = codec::encode_envelope(&codec::envelope_with(Message::StreamData(
                        d.clone(),
                    )))
                    .unwrap();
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
        let mut eng = StreamEngine::new(out_tx, done_tx);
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
        let mut eng = StreamEngine::new(out_tx, done_tx);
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

    #[tokio::test]
    async fn duplicate_outbound_stream_id_ignored() {
        let (out_tx, mut _out_rx) = mpsc::channel::<Envelope>(64);
        let (done_tx, _done_rx) = mpsc::channel::<Completed>(1);
        let mut eng = StreamEngine::new(out_tx, done_tx);
        eng.start_outbound(5, Source::Mem(vec![0u8; 200_000]), Compression::None);
        eng.start_outbound(5, Source::Mem(vec![1u8; 200_000]), Compression::None);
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
        let mut eng = StreamEngine::new(out_tx, done_tx);
        eng.start_outbound(7, Source::Mem(vec![0u8; 200_000]), Compression::None);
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
