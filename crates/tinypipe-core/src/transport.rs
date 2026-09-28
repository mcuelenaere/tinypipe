//! TLS WebSocket transport to a KVM relay candidate.
//!
//! Lifecycle:
//!
//! 1. Open a TCP6 connection to `[<peer>%<iface>]:7782`.
//! 2. Wrap it in TLS with [`SelfSignedRelay`]: the relay's certificate is
//!    self-signed, so any certificate is accepted *provided the peer proves it
//!    holds that certificate's key* (the handshake signatures are verified).
//! 3. Before sending anything, hold the certificate to the device's pin
//!    ([`check_pin`]): the hash stored the first time we connected after the
//!    user allowed the device. A different certificate is a different device,
//!    or something in the middle — [`TransportError::RelayChanged`].
//! 4. Run the WebSocket HTTP/1.1 upgrade on `/agent`. The relay doesn't
//!    authenticate us; the client does, from our [`build_agent_hello`].
//! 5. Hand the caller a [`Connection`] that streams `v1::Envelope`s. We do
//!    **not** send a hello on WS-open. The handshake is client-initiated:
//!    when a client (web UI) eventually connects on the other side of the
//!    relay's WebRTC `host_bridge`, it ships its `ClientHello`; the session
//!    loop answers with our `AgentHello`. Until that happens the WS sits idle
//!    (modulo pings) — the steady-state "agent installed, waiting for a
//!    client" mode.
//!
//! Errors are typed so the supervisor task in `agent.rs` can map them to
//! UI states:
//!
//! - [`TransportError::RelayChanged`] → forget the device; the user is asked
//!   again.
//! - [`TransportError::Forbidden`] (`403`) → `Absent`, clipboard_sync is off
//!   on the device.
//! - [`TransportError::ServiceUnavailable`] (`503`) → retry shortly; listener
//!   not yet bound.
//! - [`TransportError::Closed`] with a peer close code → see the spec for the
//!   `4002 disabled` / `4003 closed by the client` mapping.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::Request;
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::{ClientConfig, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_tungstenite::{client_async_with_config, WebSocketStream};
use tracing::{debug, trace};

use tinypipe_protocol::v1::{envelope, AgentHello, Capabilities, Compression, Feature};
use tinypipe_protocol::{codec, v1::Envelope};

use crate::discovery::Candidate;

#[derive(Error, Debug)]
pub enum TransportError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("ws handshake failed: {0}")]
    Handshake(String),
    #[error("the KVM device presented a different TLS certificate than when it was allowed")]
    RelayChanged,
    #[error("ws upgrade returned 403 Forbidden (clipboard_sync disabled on the KVM device)")]
    Forbidden,
    #[error("ws upgrade returned 503 Service Unavailable (listener not ready)")]
    ServiceUnavailable,
    #[error("ws upgrade returned unexpected status {0}")]
    UnexpectedStatus(u16),
    #[error("WebSocket I/O: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("codec: {0}")]
    Codec(#[from] tinypipe_protocol::CodecError),
    #[error("connection closed: code={0:?}, reason={1:?}")]
    Closed(Option<u16>, String),
}

/// Capabilities the peer (the KVM client) advertised in its `Hello`. Used by
/// outbound senders to pick a compatible compression and to decide whether
/// clipboard sync is offered at all.
#[derive(Clone, Debug, Default)]
pub struct PeerCapabilities {
    /// Compressions the peer can decode. We MUST only encode using one of these.
    pub compressions: Vec<Compression>,
    /// Versioned features the peer claims to support.
    pub features: Vec<Feature>,
}

impl PeerCapabilities {
    pub fn supports_feature(&self, f: Feature) -> bool {
        self.features.contains(&f)
    }
}

/// A connected WebSocket to the KVM relay. The session [`split`](Self::split)s
/// it straight away: a writer task owns the [`ConnSink`], the demux loop reads
/// envelopes off the [`ConnReader`]. The peer's Hello arrives as an ordinary
/// inbound envelope — the session loop hands it to
/// `ClipDriver::handle_inbound` which stores the resulting
/// [`PeerCapabilities`] internally.
pub struct Connection<S = TlsStream<TcpStream>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ws: WebSocketStream<S>,
    last_recv: Instant,
}

impl<S> Connection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Split into a read half (driven by the session demux loop) and a write
    /// half (owned by a dedicated writer task). This lets a backpressured send
    /// proceed without blocking inbound reads — required once large streams
    /// can saturate the link.
    pub fn split(self) -> (ConnSink<S>, ConnReader<S>) {
        let (sink, stream) = self.ws.split();
        (
            ConnSink { sink },
            ConnReader {
                stream,
                last_recv: self.last_recv,
            },
        )
    }
}

/// Read half of a split [`Connection`].
///
/// Tracks the wall-clock time of the most recent inbound frame of any kind
/// (binary, text, ping, pong, close attempt) so the session can implement an
/// idle-timeout — see [`Self::idle_for`].
pub struct ConnReader<S = TlsStream<TcpStream>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream: SplitStream<WebSocketStream<S>>,
    last_recv: Instant,
}

impl<S> ConnReader<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Read until the next [`Envelope`] (skipping text / ping / pong frames).
    /// Returns `Ok(None)` on a clean close.
    ///
    /// Updates the idle clock on **every** inbound frame — including ping /
    /// pong — so the idle-timeout heuristic counts the relay's own pings as
    /// liveness signals.
    pub async fn next_envelope(&mut self) -> Result<Option<Envelope>, TransportError> {
        loop {
            let Some(msg) = self.stream.next().await else {
                return Ok(None);
            };
            self.last_recv = Instant::now();
            match msg? {
                Message::Binary(bytes) => return Ok(Some(codec::decode_envelope(&bytes)?)),
                Message::Close(frame) => {
                    let (code, reason) = frame
                        .map(|CloseFrame { code, reason }| {
                            (Some(u16::from(code)), reason.to_string())
                        })
                        .unwrap_or((None, String::new()));
                    debug!(?code, %reason, "peer closed WebSocket");
                    return Err(TransportError::Closed(code, reason));
                }
                // Tungstenite handles ping → pong itself; we just record
                // the liveness signal and keep looping until the next
                // application-level frame.
                Message::Ping(_) => trace!("received ping (auto-pong queued)"),
                Message::Pong(_) => trace!("received pong"),
                Message::Text(_) | Message::Frame(_) => trace!("dropping non-binary WS message"),
            }
        }
    }

    /// How long since the last inbound frame of any kind. Used by the
    /// session loop to detect dead-but-not-closed connections (USB
    /// unplug, network failure, etc.).
    pub fn idle_for(&self) -> Duration {
        self.last_recv.elapsed()
    }
}

/// Write half of a split [`Connection`], owned by the writer task.
pub struct ConnSink<S = TlsStream<TcpStream>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    sink: SplitSink<WebSocketStream<S>, Message>,
}

impl<S> ConnSink<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub async fn send_envelope(&mut self, env: &Envelope) -> Result<(), TransportError> {
        let bytes = codec::encode_envelope(env);
        self.sink.send(Message::Binary(Bytes::from(bytes))).await?;
        Ok(())
    }

    /// Send an empty RFC 6455 §5.5.2 ping frame. The peer's pong reply
    /// arrives later on the [`ConnReader`] and resets the idle clock.
    pub async fn send_ping(&mut self) -> Result<(), TransportError> {
        self.sink.send(Message::Ping(Bytes::new())).await?;
        Ok(())
    }

    /// Initiate a graceful close on the WS.
    pub async fn close(mut self) -> Result<(), TransportError> {
        self.sink
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "tinypipe agent shutting down".into(),
            })))
            .await?;
        Ok(())
    }
}

/// Open a TLS-WebSocket connection to a discovered candidate.
///
/// `pin` is the certificate hash stored for this device, or `None` on the
/// first connection since the user allowed it. In that case `pin_first_use`
/// gets the hash of whatever answered, right after the TLS handshake — so the
/// first handshake is the one pinned, even if the upgrade then fails.
///
/// Returns as soon as the upgrade succeeds — we do **not** send our hello
/// here (see the module-level doc comment).
pub async fn open(
    candidate: &Candidate,
    pin: Option<&[u8; 32]>,
    pin_first_use: impl FnOnce(&[u8; 32]),
) -> Result<Connection, TransportError> {
    // 1. TCP connect with the zoned address. The scope_id is already on
    //    `candidate` — each platform backend fills it from the interface
    //    index of the NIC the mDNS advertisement resolved on.
    let sock_addr =
        std::net::SocketAddrV6::new(candidate.peer, candidate.tcp_port, 0, candidate.scope_id);
    let tcp = TcpStream::connect(sock_addr).await?;

    // 2. TLS: any certificate, as long as the peer holds its key.
    let tls_config = rustls_client_config();
    let connector = TlsConnector::from(Arc::new(tls_config));
    let sni = rustls_pki_types::ServerName::IpAddress(std::net::IpAddr::V6(candidate.peer).into());
    let tls_stream = connector.connect(sni, tcp).await?;

    // 3. Is this the relay the user allowed? Decided before we send a byte.
    let cert = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or_else(|| TransportError::Handshake("relay sent no certificate".into()))?;
    let cert_hash = check_pin(pin, cert.as_ref())?;
    if pin.is_none() {
        pin_first_use(&cert_hash);
    }

    // 4. Build the WS upgrade request. Tungstenite will fill in the
    //    Sec-WebSocket-Key / Version itself when we use a Request.
    let host_header = format!("[{}]:{}", candidate.peer, candidate.tcp_port);
    let req = Request::builder()
        .method("GET")
        .uri(format!("wss://{host_header}/agent"))
        .header("Host", host_header)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .header("User-Agent", USER_AGENT)
        .body(())
        .map_err(|e| TransportError::Handshake(format!("build request: {e}")))?;

    let (ws, response) = match client_async_with_config(req, tls_stream, None).await {
        Ok(pair) => pair,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            return Err(map_http_status(resp.status().as_u16()));
        }
        Err(e) => return Err(TransportError::Ws(e)),
    };

    debug!(status = %response.status(), "WS upgrade succeeded");

    // 5. Done — the WS is open and idle. We do NOT send our hello here:
    //    the client (web UI on the other side of the relay's WebRTC
    //    `host_bridge`) initiates the handshake, and the session loop
    //    responds from the read loop. With no client connected yet, the WS
    //    sits idle modulo pings.
    Ok(Connection {
        ws,
        last_recv: Instant::now(),
    })
}

/// Hash the relay's certificate and hold it to `pin`. `None` means nothing is
/// pinned yet (first connection since the user allowed the device): any
/// certificate passes, and the returned hash is what gets pinned.
fn check_pin(pin: Option<&[u8; 32]>, cert_der: &[u8]) -> Result<[u8; 32], TransportError> {
    let seen: [u8; 32] = ring::digest::digest(&ring::digest::SHA256, cert_der)
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes");
    match pin {
        Some(pin) if *pin != seen => Err(TransportError::RelayChanged),
        _ => Ok(seen),
    }
}

/// A rustls `ClientConfig` for the relay's self-signed certificate: see
/// [`SelfSignedRelay`].
fn rustls_client_config() -> ClientConfig {
    let provider = rustls::crypto::ring::default_provider();
    let algorithms = provider.signature_verification_algorithms;
    let _ = provider.install_default(); // idempotent; ignore "already installed"

    let roots = RootCertStore::empty();
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(SelfSignedRelay(algorithms)));
    config
}

/// Accepts any certificate — the relay's is self-signed, and [`check_pin`]
/// decides whether it's the one the user allowed — but really verifies the
/// handshake signatures, so a peer can only present a certificate whose key it
/// holds. Without that, a proxy could replay the relay's (public) certificate
/// and pass the pin.
#[derive(Debug)]
struct SelfSignedRelay(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for SelfSignedRelay {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

fn map_http_status(status: u16) -> TransportError {
    match status {
        403 => TransportError::Forbidden,
        503 => TransportError::ServiceUnavailable,
        other => TransportError::UnexpectedStatus(other),
    }
}

/// Our `Capabilities.user_agent` — informational, like an HTTP User-Agent.
pub const USER_AGENT: &str = concat!("tinypipe/", env!("CARGO_PKG_VERSION"));

/// What an `AgentHello` signature covers, ahead of the client's nonce.
const HELLO_SIGNATURE_CONTEXT: &[u8] = b"tinypipe-agent-hello-v1";

/// Build our reply to a client's hello: our capabilities — the compressions
/// we can decode (NONE, DEFLATE, ZSTD, BROTLI) and our features — plus proof
/// that we hold `seed`, the Ed25519 key this device's clients know us by.
/// The proof signs the client's fresh `nonce`, so it's worthless on any other
/// connection.
pub fn build_agent_hello(seed: &[u8; 32], nonce: &[u8]) -> Envelope {
    let key = Ed25519KeyPair::from_seed_unchecked(seed).expect("any 32 bytes are an Ed25519 seed");
    // Never sign something an eavesdropper could replay: a short or missing
    // nonce gets no signature, and the client drops the bridge.
    let signature = if nonce.len() == 32 {
        key.sign(&[HELLO_SIGNATURE_CONTEXT, nonce].concat())
            .as_ref()
            .to_vec()
    } else {
        Vec::new()
    };
    codec::envelope_with(envelope::Message::AgentHello(AgentHello {
        capabilities: Some(Capabilities {
            user_agent: USER_AGENT.to_string(),
            supported_compressions: vec![
                Compression::None as i32,
                Compression::Deflate as i32,
                Compression::Zstd as i32,
                Compression::Brotli as i32,
            ],
            supported_features: vec![Feature::ClipboardV1 as i32, Feature::DragV1 as i32],
        }),
        public_key: key.public_key().as_ref().to_vec(),
        signature,
    }))
}

/// Decode the peer's `Capabilities` into a [`PeerCapabilities`]. Unknown enum
/// values are skipped (proto3 semantics); NONE is force-included as the
/// mandatory identity floor. The session adopts these fresh on every inbound
/// hello.
pub fn parse_peer_capabilities(caps: Option<Capabilities>) -> PeerCapabilities {
    let caps = caps.unwrap_or_default();
    let mut compressions: Vec<Compression> = caps
        .supported_compressions
        .into_iter()
        .filter_map(|i| Compression::try_from(i).ok())
        .filter(|c| !matches!(c, Compression::Unspecified))
        .collect();
    if !compressions.contains(&Compression::None) {
        compressions.push(Compression::None);
    }
    let features: Vec<Feature> = caps
        .supported_features
        .into_iter()
        .filter_map(|i| Feature::try_from(i).ok())
        .filter(|f| !matches!(f, Feature::Unspecified))
        .collect();
    PeerCapabilities {
        compressions,
        features,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    #[test]
    fn map_http_status_routes_typed_errors() {
        assert!(matches!(map_http_status(403), TransportError::Forbidden));
        assert!(matches!(
            map_http_status(503),
            TransportError::ServiceUnavailable
        ));
        assert!(matches!(
            map_http_status(418),
            TransportError::UnexpectedStatus(418)
        ));
    }

    #[test]
    fn build_agent_hello_signs_the_client_nonce() {
        use ring::signature::{UnparsedPublicKey, ED25519};

        let seed = [7u8; 32];
        let nonce = [9u8; 32];
        let env = build_agent_hello(&seed, &nonce);
        assert_eq!(env.version, 1);
        let Some(envelope::Message::AgentHello(h)) = env.message else {
            panic!("expected AgentHello envelope");
        };
        let caps = h.capabilities.unwrap();
        assert!(!caps.user_agent.is_empty());
        // Files can arrive by drag as well as by clipboard.
        assert!(caps
            .supported_features
            .contains(&(Feature::ClipboardV1 as i32)));
        assert!(caps.supported_features.contains(&(Feature::DragV1 as i32)));
        // NONE compression is mandatory; we also advertise the rest.
        for c in [Compression::None, Compression::Zstd, Compression::Brotli] {
            assert!(caps.supported_compressions.contains(&(c as i32)));
        }

        let key = UnparsedPublicKey::new(&ED25519, &h.public_key);
        let signed = |n: &[u8]| [HELLO_SIGNATURE_CONTEXT, n].concat();
        assert!(key.verify(&signed(&nonce), &h.signature).is_ok());
        // Bound to this nonce: useless for answering any other ClientHello.
        assert!(key.verify(&signed(&[8u8; 32]), &h.signature).is_err());

        // Same seed, same identity; no nonce, no signature.
        let Some(envelope::Message::AgentHello(bare)) = build_agent_hello(&seed, &[]).message
        else {
            panic!("expected AgentHello envelope");
        };
        assert_eq!(bare.public_key, h.public_key);
        assert!(bare.signature.is_empty());
    }

    #[test]
    fn check_pin_accepts_first_use_and_the_pinned_cert_only() {
        let pin = check_pin(None, b"relay cert").unwrap();
        assert_eq!(check_pin(Some(&pin), b"relay cert").unwrap(), pin);
        assert!(matches!(
            check_pin(Some(&pin), b"some other cert"),
            Err(TransportError::RelayChanged)
        ));
    }

    #[test]
    fn parse_peer_capabilities_happy_path() {
        let caps = parse_peer_capabilities(Some(Capabilities {
            user_agent: "regi/1.2".into(),
            supported_compressions: vec![Compression::None as i32, Compression::Deflate as i32],
            supported_features: vec![Feature::ClipboardV1 as i32],
        }));
        assert!(caps.supports_feature(Feature::ClipboardV1));
        assert!(caps.compressions.contains(&Compression::None));
        assert!(caps.compressions.contains(&Compression::Deflate));
    }

    #[test]
    fn parse_peer_capabilities_injects_none_compression() {
        // Spec-compliant senders always advertise NONE; defensive coding
        // injects it anyway if the sender forgot — or sent no capabilities.
        let caps = parse_peer_capabilities(Some(Capabilities {
            user_agent: String::new(),
            supported_compressions: vec![Compression::Deflate as i32],
            supported_features: vec![],
        }));
        assert!(caps.compressions.contains(&Compression::None));
        assert_eq!(
            parse_peer_capabilities(None).compressions,
            vec![Compression::None]
        );
    }

    #[tokio::test]
    async fn ws_round_trip_over_in_memory_duplex() {
        // Drive a `Connection` against an in-memory duplex transport
        // speaking RFC 6455 WebSocket frames at both ends. Pins the
        // codec / send / recv contract without needing TLS or the
        // HTTP upgrade.
        use tokio_tungstenite::tungstenite::protocol::Role;
        use tokio_tungstenite::WebSocketStream;

        let (a, b): (DuplexStream, DuplexStream) = tokio::io::duplex(64 * 1024);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;

        let (_sink, mut reader) = Connection {
            ws: client,
            last_recv: Instant::now(),
        }
        .split();

        // Server pushes a StreamData frame; assert next_envelope decodes it.
        let frame = codec::envelope_with(envelope::Message::StreamData(
            tinypipe_protocol::v1::StreamData {
                stream_id: 7,
                data: b"hello".to_vec(),
            },
        ));
        server
            .send(Message::Binary(Bytes::from(codec::encode_envelope(&frame))))
            .await
            .unwrap();
        let got = reader.next_envelope().await.unwrap().unwrap();
        match got.message.unwrap() {
            envelope::Message::StreamData(d) => {
                assert_eq!(d.stream_id, 7);
                assert_eq!(d.data, b"hello");
            }
            other => panic!("expected StreamData, got {other:?}"),
        }
    }
}
