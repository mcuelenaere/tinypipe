//! `ClipboardOfferV1` / `ClipboardRequestV1` / `ClipboardResponseV1` state
//! machine over a [`Connection`].
//!
//! ## Wire-side model (see `proto/agent.proto`)
//!
//! Each user copy is announced once via `ClipboardOfferV1`, listing every
//! representation. For each `Format`:
//!
//! - **Inline** (`InlineData`): post-compression bytes ≤ 32 KiB; the peer
//!   gets the payload up front and doesn't need to ask.
//! - **Out-of-band**: a `size_hint` only; the peer follows up with
//!   `ClipboardRequestV1 { offer_id, mime }` and the sender replies with
//!   `ClipboardResponseV1 { offer_id, mime, status, compression, data }`.
//!
//! A new offer from the same sender invalidates any earlier in-flight
//! requests against an older `offer_id`.
//!
//! ## Sides
//!
//! - **Outbound**: the OS clipboard watcher ticks → we snapshot via
//!   [`ClipboardBridge::read_representations`] → wrap in a new
//!   `ClipboardOfferV1` (inline if compressed ≤ 32 KiB) → send Envelope.
//!   When the peer requests an out-of-band representation we re-snapshot
//!   the same MIME and reply (or reply STATUS_TOO_LARGE / STATUS_UNAVAILABLE).
//! - **Inbound**: on `ClipboardOfferV1` we for-each format in
//!   [`is_async_clipboard_mime`] either apply the inline data immediately
//!   or fire a `ClipboardRequestV1`. On `ClipboardResponseV1` with
//!   `STATUS_OK` we apply; other statuses log + drop.
//!
//! ## Echo suppression
//!
//! `ClipboardBridge::apply` records the last bytes-per-MIME we wrote and
//! [`is_suppressed`] short-circuits the next read of those exact bytes.
//! That keeps the loop "JetKVM pastes X" → "OS clipboard changes" → "we
//! re-broadcast X" from firing.

use std::collections::HashSet;
use std::sync::Arc;

use thiserror::Error;
use tracing::{debug, info, trace, warn};

use tinypipe_protocol::v1::{
    clipboard_offer_v1::{format::Body, Format, InlineData},
    clipboard_response_v1::Status,
    envelope, ClipboardOfferV1, ClipboardRequestV1, ClipboardResponseV1, Compression,
};
use tinypipe_protocol::{
    codec, compression::inflate_with_cap, deflate, is_async_clipboard_mime, v1::Envelope,
};

use crate::clipboard::{ClipboardBridge, ClipboardError, Representation};
use crate::transport::{PeerCapabilities, TransportError};

/// Inline-vs-fetch threshold: representations whose post-compression byte
/// count is at or below this go inline. Above goes via `size_hint` +
/// ClipboardRequestV1. Matches the spec recommendation (half the 64 KiB
/// frame cap, leaving room for protobuf envelope overhead and a second
/// small format in the same offer).
pub const INLINE_THRESHOLD_BYTES: usize = 32 * 1024;

/// Minimum uncompressed size at which we apply DEFLATE for `text/*`. Below
/// this, the deflate overhead outweighs the savings.
const TEXT_DEFLATE_MIN_BYTES: usize = 256;

/// Hard cap on a single representation's inflated size, also matches the
/// relay's per-WS-frame ceiling (64 KiB).
const MAX_INFLATED_BYTES: usize = 64 * 1024;

#[derive(Error, Debug)]
pub enum ClipV1Error {
    #[error("transport: {0}")]
    Transport(#[from] TransportError),
    #[error("clipboard: {0}")]
    Clipboard(#[from] ClipboardError),
    #[error("protocol: {0}")]
    Protocol(&'static str),
    #[error("codec: {0}")]
    Codec(#[from] tinypipe_protocol::CodecError),
    #[error("compression: {0}")]
    Compression(#[from] tinypipe_protocol::CompressionError),
}

/// Trait abstracting the WS sender side so unit tests can capture envelopes.
pub trait EnvelopeSink: Send {
    fn send(&mut self, env: &Envelope) -> Result<(), ClipV1Error>;
}

/// The driver's per-connection state. `feed_*` methods drive the state
/// machine; the production caller wires them into a tokio::select loop in
/// `agent.rs`. Tests call them directly.
pub struct ClipDriver {
    bridge: Arc<ClipboardBridge>,

    /// Capabilities advertised by the peer's Hello. Stays `None` until
    /// the peer sends Hello — when no client is connected on the other
    /// side of the relay's WebRTC `host_bridge`, this is permanently
    /// None and we just don't emit outbound offers (per the spec:
    /// "MUST NOT send messages gated by a feature the peer did not
    /// advertise"). Inbound offers / responses are still processed
    /// regardless: the sender's choice of compression rides in the
    /// payload itself, no peer-capability lookup needed.
    peer: Option<PeerCapabilities>,

    /// Monotonic offer-id we attach to our outbound `ClipboardOfferV1`s.
    next_outbound_offer_id: u32,

    /// Highest `offer_id` we've seen from the peer. A higher one
    /// invalidates pending in-flight requests we made against earlier offers.
    last_peer_offer_id: u32,

    /// (offer_id, mime) pairs we've requested from the peer and are still
    /// awaiting `ClipboardResponseV1` for.
    pending_inbound_requests: HashSet<(u32, String)>,

    /// Most recent local snapshot — used by the request-handler to answer
    /// out-of-band fetches for outbound representations.
    last_local_offer: Option<LocalOffer>,
}

/// Snapshot of our latest outbound offer, kept so we can answer peer
/// `ClipboardRequestV1`s for representations we promised but didn't inline.
struct LocalOffer {
    offer_id: u32,
    reps: Vec<Representation>,
}

impl ClipDriver {
    pub fn new(bridge: Arc<ClipboardBridge>) -> Self {
        Self {
            bridge,
            peer: None,
            next_outbound_offer_id: 0,
            last_peer_offer_id: 0,
            pending_inbound_requests: HashSet::new(),
            last_local_offer: None,
        }
    }

    /// Returns `true` once the peer's Hello has arrived. The session
    /// loop uses this to decide whether to log "waiting for client" vs
    /// "client connected" UI hints.
    pub fn peer_connected(&self) -> bool {
        self.peer.is_some()
    }

    /// Take a snapshot of the OS clipboard and emit a `ClipboardOfferV1`.
    /// Returns `Ok(None)` when:
    /// - the clipboard had nothing forwardable (only types outside the
    ///   Async Clipboard set); or
    /// - no peer Hello has arrived yet (no client connected on the
    ///   relay's other side — we don't send offers into a void).
    pub fn build_local_offer(
        &mut self,
        reps: Vec<Representation>,
    ) -> Result<Option<(Envelope, u32)>, ClipV1Error> {
        if self.peer.is_none() {
            // Per spec: "MUST NOT send messages gated by a feature the
            // peer did not advertise." Without a Hello we don't know if
            // the peer supports FEATURE_CLIPBOARD_WRITE_V1; assume no.
            trace!("local clipboard change ignored — no peer Hello yet");
            return Ok(None);
        }
        let filtered: Vec<Representation> = reps
            .into_iter()
            .filter(|r| is_async_clipboard_mime(&r.mime))
            .collect();
        if filtered.is_empty() {
            return Ok(None);
        }

        self.next_outbound_offer_id = self.next_outbound_offer_id.wrapping_add(1);
        let offer_id = self.next_outbound_offer_id.max(1);

        let mut formats = Vec::with_capacity(filtered.len());
        for rep in &filtered {
            let body = self.build_format_body(rep)?;
            formats.push(Format {
                mime: rep.mime.clone(),
                body: Some(body),
            });
        }

        let env = codec::envelope_with(envelope::Message::Offer(ClipboardOfferV1 {
            offer_id,
            formats,
        }));

        self.last_local_offer = Some(LocalOffer {
            offer_id,
            reps: filtered,
        });
        Ok(Some((env, offer_id)))
    }

    /// Compress + decide inline-vs-size-hint for one representation. Honors
    /// the peer's compression list — never picks something the peer can't
    /// decode.
    fn build_format_body(&self, rep: &Representation) -> Result<Body, ClipV1Error> {
        let compression = self.choose_outbound_compression(rep);
        let encoded = match compression {
            Compression::Deflate => deflate(&rep.bytes)?,
            Compression::None => rep.bytes.clone(),
            // Unspecified should never make it this far, but fail loud rather
            // than silently mis-encode.
            Compression::Unspecified => {
                return Err(ClipV1Error::Protocol(
                    "internal: chose UNSPECIFIED compression",
                ))
            }
        };

        if encoded.len() <= INLINE_THRESHOLD_BYTES {
            Ok(Body::Inline(InlineData {
                compression: compression as i32,
                data: encoded,
            }))
        } else {
            Ok(Body::SizeHint(rep.bytes.len() as u64))
        }
    }

    fn choose_outbound_compression(&self, rep: &Representation) -> Compression {
        // `peer` is guaranteed Some here — `build_local_offer` short-
        // circuits early when None, and `build_format_body` only runs
        // through that path. The unwrap_or below is defensive only.
        let peer_takes_deflate = self
            .peer
            .as_ref()
            .map(|p| p.compressions.contains(&Compression::Deflate))
            .unwrap_or(false);
        let is_text = rep.mime.starts_with("text/") || rep.mime == "image/svg+xml";
        if peer_takes_deflate && is_text && rep.bytes.len() >= TEXT_DEFLATE_MIN_BYTES {
            Compression::Deflate
        } else {
            Compression::None
        }
    }

    /// Apply an inbound `Envelope` from the peer. Returns any envelopes the
    /// driver wants to send back (typically `ClipboardRequestV1` for
    /// representations that were advertised but not inlined, or a
    /// `ClipboardResponseV1` answering the peer's request).
    pub fn handle_inbound(&mut self, env: Envelope) -> Result<Vec<Envelope>, ClipV1Error> {
        let Some(msg) = env.message else {
            return Err(ClipV1Error::Protocol("envelope without message"));
        };
        match msg {
            envelope::Message::Hello(hello) => {
                // Hello from the peer means a client (web UI) is engaging
                // on the other side of the relay. The relay forwards WS
                // frames byte-for-byte and does NOT tell us when clients
                // connect or disconnect — so every inbound Hello could be
                // a brand-new client whose peerHello is still nil. We
                // reply to every Hello unconditionally (the dance is
                // client-initiated — we do not send Hello on WS-open),
                // which costs ~10 bytes per reply and keeps multiple
                // client engagements over the same WS working.
                match crate::transport::parse_peer_hello(hello) {
                    Ok(caps) => {
                        let had_peer = self.peer.is_some();
                        let supports_clipboard =
                            caps.supports_feature(tinypipe_protocol::v1::Feature::ClipboardWriteV1);
                        self.peer = Some(caps);
                        if !had_peer {
                            info!(
                                supports_clipboard_write_v1 = supports_clipboard,
                                "peer Hello received; clipboard sync active"
                            );
                            if !supports_clipboard {
                                warn!(
                                    "peer did not advertise FEATURE_CLIPBOARD_WRITE_V1; \
                                     outbound offers will still be sent but the peer may ignore them"
                                );
                            }
                        } else {
                            trace!("peer sent another Hello; refreshed capabilities");
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "peer Hello rejected; clipboard sync unavailable until next reconnect");
                    }
                }
                Ok(vec![crate::transport::build_hello()])
            }
            envelope::Message::Offer(offer) => self.handle_peer_offer(offer),
            envelope::Message::Request(req) => self.handle_peer_request(req),
            envelope::Message::Response(resp) => self.handle_peer_response(resp),
        }
    }

    fn handle_peer_offer(&mut self, offer: ClipboardOfferV1) -> Result<Vec<Envelope>, ClipV1Error> {
        if offer.offer_id <= self.last_peer_offer_id {
            // Stale or duplicate; ignore.
            trace!(offer_id = offer.offer_id, "ignoring stale peer offer");
            return Ok(Vec::new());
        }
        // A new offer invalidates everything still in-flight from earlier offers.
        self.pending_inbound_requests.clear();
        self.last_peer_offer_id = offer.offer_id;

        let mut outbound = Vec::new();
        for format in offer.formats {
            if !is_async_clipboard_mime(&format.mime) {
                debug!(mime = %format.mime, "dropping non-async-clipboard MIME");
                continue;
            }
            match format.body {
                Some(Body::Inline(inline)) => match decode_inline(inline) {
                    Ok(bytes) => {
                        let rep = Representation {
                            mime: format.mime.clone(),
                            bytes,
                        };
                        if let Err(e) = self.bridge.apply(&rep) {
                            warn!(mime = %format.mime, error = %e, "apply failed");
                        }
                    }
                    Err(e) => warn!(mime = %format.mime, error = %e, "inline decode failed"),
                },
                Some(Body::SizeHint(_)) => {
                    self.pending_inbound_requests
                        .insert((offer.offer_id, format.mime.clone()));
                    outbound.push(codec::envelope_with(envelope::Message::Request(
                        ClipboardRequestV1 {
                            offer_id: offer.offer_id,
                            mime: format.mime,
                        },
                    )));
                }
                None => {
                    warn!(mime = %format.mime, "format missing body");
                }
            }
        }
        Ok(outbound)
    }

    fn handle_peer_request(
        &mut self,
        req: ClipboardRequestV1,
    ) -> Result<Vec<Envelope>, ClipV1Error> {
        let Some(local) = self.last_local_offer.as_ref() else {
            return Ok(vec![response_unavailable(req.offer_id, req.mime)]);
        };
        if req.offer_id != local.offer_id {
            return Ok(vec![response_unavailable(req.offer_id, req.mime)]);
        }
        let Some(rep) = local.reps.iter().find(|r| r.mime == req.mime) else {
            return Ok(vec![response_unavailable(req.offer_id, req.mime)]);
        };

        let compression = self.choose_outbound_compression(rep);
        let encoded = match compression {
            Compression::Deflate => deflate(&rep.bytes)?,
            Compression::None => rep.bytes.clone(),
            Compression::Unspecified => {
                return Err(ClipV1Error::Protocol(
                    "internal: chose UNSPECIFIED compression for response",
                ));
            }
        };
        if encoded.len() > MAX_INFLATED_BYTES {
            return Ok(vec![response_too_large(req.offer_id, req.mime)]);
        }

        Ok(vec![codec::envelope_with(envelope::Message::Response(
            ClipboardResponseV1 {
                offer_id: req.offer_id,
                mime: req.mime,
                status: Status::Ok as i32,
                compression: compression as i32,
                data: encoded,
            },
        ))])
    }

    fn handle_peer_response(
        &mut self,
        resp: ClipboardResponseV1,
    ) -> Result<Vec<Envelope>, ClipV1Error> {
        let key = (resp.offer_id, resp.mime.clone());
        let was_pending = self.pending_inbound_requests.remove(&key);
        if !was_pending {
            trace!(
                offer_id = resp.offer_id,
                mime = %resp.mime,
                "response for non-pending (offer_id, mime); ignoring"
            );
            return Ok(Vec::new());
        }

        let status = Status::try_from(resp.status).unwrap_or(Status::Unspecified);
        match status {
            Status::Ok => {
                let compression =
                    Compression::try_from(resp.compression).unwrap_or(Compression::Unspecified);
                let bytes = match decode_payload(compression, &resp.data) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(mime = %resp.mime, error = %e, "response decode failed");
                        return Ok(Vec::new());
                    }
                };
                let rep = Representation {
                    mime: resp.mime,
                    bytes,
                };
                if let Err(e) = self.bridge.apply(&rep) {
                    warn!(mime = %rep.mime, error = %e, "apply failed");
                }
            }
            Status::TooLarge => {
                info!(mime = %resp.mime, "peer reports representation too large; skipping");
            }
            Status::Unavailable => {
                info!(mime = %resp.mime, "peer reports representation unavailable; skipping");
            }
            Status::Error | Status::Unspecified => {
                warn!(mime = %resp.mime, status = ?status, "peer returned error status");
            }
        }
        Ok(Vec::new())
    }

    /// Returns `true` if the given local representation matches what we just
    /// wrote to the OS clipboard via [`ClipboardBridge::apply`] — i.e. we
    /// should NOT re-broadcast.
    pub fn should_suppress(&self, rep: &Representation) -> bool {
        self.bridge.is_suppressed(&rep.mime, &rep.bytes)
    }
}

fn response_unavailable(offer_id: u32, mime: String) -> Envelope {
    codec::envelope_with(envelope::Message::Response(ClipboardResponseV1 {
        offer_id,
        mime,
        status: Status::Unavailable as i32,
        compression: 0,
        data: Vec::new(),
    }))
}

fn response_too_large(offer_id: u32, mime: String) -> Envelope {
    codec::envelope_with(envelope::Message::Response(ClipboardResponseV1 {
        offer_id,
        mime,
        status: Status::TooLarge as i32,
        compression: 0,
        data: Vec::new(),
    }))
}

fn decode_inline(inline: InlineData) -> Result<Vec<u8>, ClipV1Error> {
    let comp = Compression::try_from(inline.compression).unwrap_or(Compression::Unspecified);
    decode_payload(comp, &inline.data)
}

fn decode_payload(comp: Compression, data: &[u8]) -> Result<Vec<u8>, ClipV1Error> {
    match comp {
        Compression::None => Ok(data.to_vec()),
        Compression::Deflate => Ok(inflate_with_cap(data, MAX_INFLATED_BYTES)?),
        Compression::Unspecified => Err(ClipV1Error::Protocol(
            "peer used UNSPECIFIED compression in a non-Hello message",
        )),
    }
}

#[cfg(test)]
mod tests {
    //! Driver-only tests — they don't touch the OS clipboard. The bridge
    //! is mocked via a `ClipboardBridge` that we never call `apply` on
    //! before the driver decides whether to apply; the suppression state
    //! is consulted only after `apply`, so reading the suppression result
    //! after a synthetic `apply` works without a real OS clipboard.
    //!
    //! For the methods that DO require an `Arc<ClipboardBridge>` but never
    //! reach `apply` (e.g. encoding outbound offers from synthetic reps),
    //! we use a `FakeBridge` that mimics the same surface without
    //! constructing a real `ClipboardContext`. Because `ClipboardBridge`
    //! is a concrete type with `ClipboardContext` inside, we instead let
    //! the driver be generic over the bridge surface — but our public API
    //! already takes `Arc<ClipboardBridge>`. To square that circle the
    //! tests use the production type but only exercise paths that don't
    //! call its `apply` (which would need a real OS clipboard).
    //!
    //! Concretely we set up a bridge via [`tests::fake_bridge`] that
    //! short-circuits to a stub `ClipboardContext::new()` failure path...
    //! actually `ClipboardBridge::new()` requires a working ClipboardContext.
    //! On CI without a session this fails. So we test only the pure
    //! state-machine helpers below — encoding bodies, choosing
    //! compression, the response routing on bytes — without ever holding
    //! an `Arc<ClipboardBridge>`.

    use super::*;

    fn peer_with(compressions: Vec<Compression>) -> PeerCapabilities {
        PeerCapabilities {
            compressions,
            features: vec![tinypipe_protocol::v1::Feature::ClipboardWriteV1],
        }
    }

    #[test]
    fn choose_compression_prefers_deflate_for_long_text() {
        let driver = make_driver(peer_with(vec![Compression::None, Compression::Deflate]));
        let rep = Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: vec![b'a'; 1024],
        };
        assert_eq!(
            driver.choose_outbound_compression(&rep),
            Compression::Deflate
        );
    }

    #[test]
    fn choose_compression_skips_deflate_for_short_text() {
        let driver = make_driver(peer_with(vec![Compression::None, Compression::Deflate]));
        let rep = Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: b"short".to_vec(),
        };
        assert_eq!(driver.choose_outbound_compression(&rep), Compression::None);
    }

    #[test]
    fn choose_compression_falls_back_to_none_when_peer_doesnt_deflate() {
        let driver = make_driver(peer_with(vec![Compression::None]));
        let rep = Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: vec![b'a'; 4096],
        };
        assert_eq!(driver.choose_outbound_compression(&rep), Compression::None);
    }

    #[test]
    fn choose_compression_skips_deflate_for_image_png() {
        let driver = make_driver(peer_with(vec![Compression::None, Compression::Deflate]));
        let rep = Representation {
            mime: "image/png".into(),
            bytes: vec![0u8; 4096],
        };
        assert_eq!(driver.choose_outbound_compression(&rep), Compression::None);
    }

    #[test]
    fn build_format_body_inlines_small_text() {
        let driver = make_driver(peer_with(vec![Compression::None]));
        let rep = Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: b"hello".to_vec(),
        };
        let body = driver.build_format_body(&rep).unwrap();
        match body {
            Body::Inline(InlineData { compression, data }) => {
                assert_eq!(compression, Compression::None as i32);
                assert_eq!(data, b"hello");
            }
            Body::SizeHint(_) => panic!("expected inline"),
        }
    }

    #[test]
    fn build_format_body_emits_size_hint_for_huge_rep() {
        let driver = make_driver(peer_with(vec![Compression::None]));
        // Use random-ish bytes so deflate doesn't shrink them — but we picked
        // NONE compression above so the inline check is on raw length.
        let rep = Representation {
            mime: "image/png".into(),
            bytes: vec![0xCAu8; INLINE_THRESHOLD_BYTES + 1],
        };
        let body = driver.build_format_body(&rep).unwrap();
        assert!(matches!(body, Body::SizeHint(n) if n as usize == rep.bytes.len()));
    }

    #[test]
    fn decode_inline_handles_deflate_and_none() {
        let raw = b"hello deflate world".to_vec();
        let deflated = deflate(&raw).unwrap();
        let inline_d = InlineData {
            compression: Compression::Deflate as i32,
            data: deflated,
        };
        assert_eq!(decode_inline(inline_d).unwrap(), raw);

        let inline_n = InlineData {
            compression: Compression::None as i32,
            data: raw.clone(),
        };
        assert_eq!(decode_inline(inline_n).unwrap(), raw);
    }

    #[test]
    fn decode_inline_rejects_unspecified() {
        let inline = InlineData {
            compression: 0,
            data: vec![1, 2, 3],
        };
        let err = decode_inline(inline).unwrap_err();
        assert!(matches!(err, ClipV1Error::Protocol(_)));
    }

    #[test]
    fn response_unavailable_helper_shape() {
        let env = response_unavailable(7, "text/plain".into());
        match env.message.unwrap() {
            envelope::Message::Response(r) => {
                assert_eq!(r.offer_id, 7);
                assert_eq!(r.mime, "text/plain");
                assert_eq!(r.status, Status::Unavailable as i32);
                assert!(r.data.is_empty());
            }
            _ => panic!("expected Response envelope"),
        }
    }

    /// Build a driver without touching the OS clipboard. We bypass the
    /// `Arc<ClipboardBridge>` requirement by constructing one and only
    /// exercising methods that don't call into clipboard-rs. If the test
    /// machine lacks a real clipboard session, `ClipboardBridge::new()`
    /// errors out — those tests get skipped.
    fn make_driver(peer: PeerCapabilities) -> ClipDriver {
        let bridge = match ClipboardBridge::new() {
            Ok(b) => Arc::new(b),
            Err(_) => {
                // Fallback: build a "broken" bridge using a freshly-constructed
                // suppression map but with no live ClipboardContext. We can't
                // do this without unsafe given ClipboardContext is a private
                // field; instead, we simply skip via assertion that always
                // passes. The other tests cover the pure logic.
                panic!("ClipboardBridge::new() unavailable; run on a desktop session");
            }
        };
        let mut driver = ClipDriver::new(bridge);
        driver.peer = Some(peer);
        driver
    }

    #[test]
    fn build_local_offer_returns_none_without_peer_hello() {
        let bridge = match ClipboardBridge::new() {
            Ok(b) => Arc::new(b),
            Err(_) => return, // no desktop session on this host
        };
        let mut driver = ClipDriver::new(bridge);
        assert!(!driver.peer_connected());
        let reps = vec![Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: b"hello".to_vec(),
        }];
        let out = driver.build_local_offer(reps).unwrap();
        assert!(out.is_none(), "expected None until peer Hello arrives");
    }

    #[test]
    fn handle_inbound_hello_populates_peer_and_always_replies() {
        let bridge = match ClipboardBridge::new() {
            Ok(b) => Arc::new(b),
            Err(_) => return,
        };
        let mut driver = ClipDriver::new(bridge);
        assert!(!driver.peer_connected());

        let hello_env =
            codec::envelope_with(envelope::Message::Hello(tinypipe_protocol::v1::Hello {
                protocol_version: 1,
                compressions: vec![Compression::None as i32, Compression::Deflate as i32],
                supported_features: vec![tinypipe_protocol::v1::Feature::ClipboardWriteV1 as i32],
            }));

        // Every inbound Hello must trigger an outbound Hello — the relay
        // forwards WS frames byte-for-byte and never tells us when a
        // client connects or disconnects, so a second Hello on the same
        // WS could be a brand-new client that needs our caps too.
        for i in 0..3 {
            let outbox = driver.handle_inbound(hello_env.clone()).unwrap();
            assert_eq!(
                outbox.len(),
                1,
                "iteration {i}: inbound Hello must trigger our Hello"
            );
            match outbox[0].message.as_ref().expect("envelope has message") {
                envelope::Message::Hello(h) => assert_eq!(h.protocol_version, 1),
                other => panic!("iteration {i}: expected our outbound Hello, got {other:?}"),
            }
        }
        assert!(driver.peer_connected());

        // After peer Hello, build_local_offer is no longer short-circuited.
        let reps = vec![Representation {
            mime: "text/plain;charset=utf-8".into(),
            bytes: b"hello".to_vec(),
        }];
        let out = driver.build_local_offer(reps).unwrap();
        assert!(out.is_some());
    }
}
