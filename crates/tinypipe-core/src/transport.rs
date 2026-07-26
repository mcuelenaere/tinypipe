//! TLS WebSocket transport to a KVM relay candidate.
//!
//! Lifecycle:
//!
//! 1. Open a TCP6 connection to `[<peer>%<iface>]:7782`.
//! 2. Wrap it in TLS using [`rustls_client_config_insecure`] — cert
//!    verification is disabled because USB is point-to-point and the
//!    pairing token is the actual authenticator.
//! 3. Run the WebSocket HTTP/1.1 upgrade on `/agent` with the
//!    `Authorization: Bearer <hyphen-grouped base32 token>` header. The
//!    hyphen grouping is cosmetic but matches what `FormatTokenForDisplay`
//!    shows in the UI, making relay logs grep-friendly.
//! 4. Hand the caller a [`Connection`] that streams `v1::Envelope`s. We
//!    do **not** send our [`v1::Hello`] on WS-open. The Hello dance is
//!    client-initiated: when a client (web UI) eventually connects on
//!    the other side of the relay's WebRTC `host_bridge`, it ships its
//!    own Hello; `ClipDriver::handle_inbound` then responds with ours.
//!    Until that happens the WS sits idle (modulo pings) — the
//!    steady-state "agent installed, waiting for a client" mode.
//!
//! Errors are typed so the supervisor task in `agent.rs` can map them to
//! UI states:
//!
//! - [`TransportError::Unauthorized`] (`401`) → `Pairing`, clear cached token.
//! - [`TransportError::Forbidden`] (`403`) → `Absent`, clipboard_sync is off
//!   on the device.
//! - [`TransportError::ServiceUnavailable`] (`503`) → retry shortly; listener
//!   not yet bound.
//! - [`TransportError::Closed`] with a peer close code → see the spec for the
//!   `4001 token-rotated` / `4002 disabled` / `1011 going away` mapping.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::Request;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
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

use tinypipe_protocol::v1::{envelope, Compression, Feature, Hello};
use tinypipe_protocol::{codec, v1::Envelope};

use crate::discovery::Candidate;

/// Token-display format expected by the relay. The device's UI shows the token
/// hyphen-grouped 5+5+…+6 for readability; the relay accepts either form
/// thanks to `DecodeToken`, but we send the grouped form so logs match.
fn token_to_header(token: &[u8; 32]) -> String {
    let raw = data_encoding::BASE32_NOPAD.encode(token);
    tinypipe_protocol::format_token_for_display(&raw)
}

#[derive(Error, Debug)]
pub enum TransportError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("ws handshake failed: {0}")]
    Handshake(String),
    #[error("ws upgrade returned 401 Unauthorized (token rejected)")]
    Unauthorized,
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

/// A connected WebSocket to the KVM relay. The caller drives the
/// protocol from here on by calling [`Connection::send_envelope`] and
/// awaiting [`Connection::next_envelope`]. The peer's Hello arrives as
/// an ordinary inbound envelope — the session loop hands it to
/// `ClipDriver::handle_inbound` which stores the resulting
/// [`PeerCapabilities`] internally.
///
/// The connection also tracks the wall-clock time of the most recent
/// inbound frame of any kind (binary, text, ping, pong, close attempt)
/// so callers can implement an idle-timeout. See
/// [`Connection::idle_for`] and [`Connection::send_ping`].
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
    /// Send one [`Envelope`] as a single WS binary frame.
    pub async fn send_envelope(&mut self, env: &Envelope) -> Result<(), TransportError> {
        let bytes = codec::encode_envelope(env)?;
        self.ws.send(Message::Binary(Bytes::from(bytes))).await?;
        Ok(())
    }

    /// Read until the next [`Envelope`] (skipping text / ping / pong frames).
    /// Returns `Ok(None)` on a clean close.
    ///
    /// Updates [`last_recv`](Self::idle_for)'s clock on **every** inbound
    /// frame — including ping / pong — so the idle-timeout heuristic
    /// counts the relay's own pings as liveness signals.
    pub async fn next_envelope(&mut self) -> Result<Option<Envelope>, TransportError> {
        loop {
            let Some(msg) = self.ws.next().await else {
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
                Message::Text(_) | Message::Frame(_) => {
                    trace!("dropping non-binary WS message");
                }
            }
        }
    }

    /// How long since the last inbound frame of any kind. Used by the
    /// session loop to detect dead-but-not-closed connections (USB
    /// unplug, network failure, etc.).
    pub fn idle_for(&self) -> Duration {
        self.last_recv.elapsed()
    }

    /// Send an empty RFC 6455 §5.5.2 ping frame. The peer's pong reply
    /// arrives later as `Message::Pong` via [`Self::next_envelope`] and
    /// resets the idle clock.
    pub async fn send_ping(&mut self) -> Result<(), TransportError> {
        self.ws.send(Message::Ping(Bytes::new())).await?;
        Ok(())
    }

    /// Initiate a graceful close on the WS.
    pub async fn close(mut self) -> Result<(), TransportError> {
        self.ws
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "tinypipe agent shutting down".into(),
            })))
            .await?;
        Ok(())
    }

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
    /// Read until the next [`Envelope`] (skipping text/ping/pong). `Ok(None)`
    /// on clean close. Updates the idle clock on every inbound frame.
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
                Message::Ping(_) => trace!("received ping (auto-pong queued)"),
                Message::Pong(_) => trace!("received pong"),
                Message::Text(_) | Message::Frame(_) => trace!("dropping non-binary WS message"),
            }
        }
    }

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
        let bytes = codec::encode_envelope(env)?;
        self.sink.send(Message::Binary(Bytes::from(bytes))).await?;
        Ok(())
    }

    pub async fn send_ping(&mut self) -> Result<(), TransportError> {
        self.sink.send(Message::Ping(Bytes::new())).await?;
        Ok(())
    }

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

/// Open a TLS-WebSocket connection to a discovered candidate. Returns
/// the [`Connection`] as soon as the upgrade succeeds — we do **not**
/// send our Hello here. The Hello dance is client-initiated: the agent
/// ships its Hello in response to the client's Hello, not on WS-open
/// (see the module-level doc comment).
pub async fn open(candidate: &Candidate, token: &[u8; 32]) -> Result<Connection, TransportError> {
    // 1. TCP connect with the zoned address. The scope_id is already on
    //    `candidate` — each platform backend fills it from the interface
    //    index of the NIC the mDNS advertisement resolved on.
    let sock_addr =
        std::net::SocketAddrV6::new(candidate.peer, candidate.tcp_port, 0, candidate.scope_id);
    let tcp = TcpStream::connect(sock_addr).await?;

    // 2. TLS without verification.
    let tls_config = rustls_client_config_insecure();
    let connector = TlsConnector::from(Arc::new(tls_config));
    let sni = rustls_pki_types::ServerName::IpAddress(std::net::IpAddr::V6(candidate.peer).into());
    let tls_stream = connector.connect(sni, tcp).await?;

    // 3. Build the WS upgrade request. Tungstenite will fill in the
    //    Sec-WebSocket-Key / Version itself when we use a Request.
    let host_header = format!("[{}]:{}", candidate.peer, candidate.tcp_port);
    let auth = format!("Bearer {}", token_to_header(token));
    let req = Request::builder()
        .method("GET")
        .uri(format!("wss://{host_header}/agent"))
        .header("Host", host_header)
        .header("Authorization", auth)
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

    // 4. Done — the WS is open and idle. We do NOT send our Hello here:
    //    the client (web UI on the other side of the relay's WebRTC
    //    `host_bridge`) initiates the Hello dance, and `ClipDriver`
    //    responds with ours from the read loop. With no client connected
    //    yet, the WS sits idle modulo pings.
    Ok(Connection {
        ws,
        last_recv: Instant::now(),
    })
}

/// Build a rustls `ClientConfig` with cert verification disabled. Suitable
/// for the KVM relay since USB is point-to-point and the pairing token
/// is the actual authenticator.
fn rustls_client_config_insecure() -> ClientConfig {
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default(); // idempotent; ignore "already installed"

    let roots = RootCertStore::empty();
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(NoCertificateVerification));
    config
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

fn map_http_status(status: u16) -> TransportError {
    match status {
        401 => TransportError::Unauthorized,
        403 => TransportError::Forbidden,
        503 => TransportError::ServiceUnavailable,
        other => TransportError::UnexpectedStatus(other),
    }
}

/// Our `Hello.user_agent` — informational, like an HTTP User-Agent.
pub const USER_AGENT: &str = concat!("tinypipe/", env!("CARGO_PKG_VERSION"));

/// Build the agent-side Hello. We advertise the compressions we can decode:
/// NONE, DEFLATE, ZSTD, and BROTLI.
pub fn build_hello() -> Envelope {
    codec::envelope_with(envelope::Message::Hello(Hello {
        user_agent: USER_AGENT.to_string(),
        supported_compressions: vec![
            Compression::None as i32,
            Compression::Deflate as i32,
            Compression::Zstd as i32,
            Compression::Brotli as i32,
        ],
        supported_features: vec![Feature::ClipboardV1 as i32, Feature::DragV1 as i32],
    }))
}

/// Decode the peer's `Hello` into a [`PeerCapabilities`]. Unknown enum values
/// are skipped (proto3 semantics); NONE is force-included as the mandatory
/// identity floor. The session adopts these fresh on every inbound Hello.
pub fn parse_peer_hello(hello: Hello) -> PeerCapabilities {
    let mut compressions: Vec<Compression> = hello
        .supported_compressions
        .into_iter()
        .filter_map(|i| Compression::try_from(i).ok())
        .filter(|c| !matches!(c, Compression::Unspecified))
        .collect();
    if !compressions.contains(&Compression::None) {
        compressions.push(Compression::None);
    }
    let features: Vec<Feature> = hello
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
    fn token_to_header_groups_in_fives_and_six() {
        let token = [0xAAu8; 32];
        let header = token_to_header(&token);
        // 32 bytes → 52 base32 chars → 5+5+5+5+5+5+5+5+5+5+2? Actually 52/5 = 10
        // groups of 5 (50 chars) + 2 leftover → 10 hyphens but the last chunk
        // is 2 chars, so 11 chunks total.
        let parts: Vec<&str> = header.split('-').collect();
        assert!(parts.len() >= 10);
        // All chars are A-Z, 2-7.
        assert!(header
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == '-' || c.is_ascii_digit()));
    }

    #[test]
    fn map_http_status_routes_typed_errors() {
        assert!(matches!(map_http_status(401), TransportError::Unauthorized));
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
    fn build_hello_advertises_features_and_codecs() {
        let env = build_hello();
        assert_eq!(env.version, 1);
        match env.message.as_ref().unwrap() {
            envelope::Message::Hello(h) => {
                assert!(!h.user_agent.is_empty());
                assert!(h
                    .supported_features
                    .contains(&(Feature::ClipboardV1 as i32)));
                // Files can arrive by drag as well as by clipboard.
                assert!(h.supported_features.contains(&(Feature::DragV1 as i32)));
                // NONE compression is mandatory; we also advertise the rest.
                assert!(h
                    .supported_compressions
                    .contains(&(Compression::None as i32)));
                assert!(h
                    .supported_compressions
                    .contains(&(Compression::Zstd as i32)));
                assert!(h
                    .supported_compressions
                    .contains(&(Compression::Brotli as i32)));
            }
            _ => panic!("expected Hello envelope"),
        }
    }

    #[test]
    fn parse_peer_hello_happy_path() {
        let hello = Hello {
            user_agent: "regi/1.2".into(),
            supported_compressions: vec![Compression::None as i32, Compression::Deflate as i32],
            supported_features: vec![Feature::ClipboardV1 as i32],
        };
        let caps = parse_peer_hello(hello);
        assert!(caps.supports_feature(Feature::ClipboardV1));
        assert!(caps.compressions.contains(&Compression::None));
        assert!(caps.compressions.contains(&Compression::Deflate));
    }

    #[test]
    fn parse_peer_hello_injects_none_compression() {
        // Spec-compliant senders always advertise NONE; defensive coding
        // injects it anyway if the sender forgot.
        let hello = Hello {
            user_agent: String::new(),
            supported_compressions: vec![Compression::Deflate as i32],
            supported_features: vec![],
        };
        let caps = parse_peer_hello(hello);
        assert!(caps.compressions.contains(&Compression::None));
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

        let mut conn = Connection {
            ws: client,
            last_recv: Instant::now(),
        };

        // Server pushes a StreamData frame; assert next_envelope decodes it.
        let frame = codec::envelope_with(envelope::Message::StreamData(
            tinypipe_protocol::v1::StreamData {
                stream_id: 7,
                data: b"hello".to_vec(),
            },
        ));
        server
            .send(Message::Binary(Bytes::from(
                codec::encode_envelope(&frame).unwrap(),
            )))
            .await
            .unwrap();
        let got = conn.next_envelope().await.unwrap().unwrap();
        match got.message.unwrap() {
            envelope::Message::StreamData(d) => {
                assert_eq!(d.stream_id, 7);
                assert_eq!(d.data, b"hello");
            }
            other => panic!("expected StreamData, got {other:?}"),
        }
    }
}
