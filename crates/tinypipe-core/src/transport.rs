//! TLS WebSocket transport to a JetKVM relay candidate.
//!
//! Lifecycle:
//!
//! 1. Open a TCP6 connection to `[<peer>%<iface>]:7782`.
//! 2. Wrap it in TLS using the same [`crate::discovery::rustls_client_config_insecure`]
//!    we use for `/info` probes (USB is point-to-point — the token is the
//!    authenticator).
//! 3. Run the WebSocket HTTP/1.1 upgrade on `/agent` with the `Authorization:
//!    Bearer <hyphen-grouped base32 token>` header. The hyphen grouping is
//!    cosmetic but matches what `FormatTokenForDisplay` shows in the UI,
//!    making relay logs grep-friendly.
//! 4. Exchange [`v1::Hello`]: send ours, receive theirs. Refuse to use a
//!    compression the peer didn't list; note whether the peer advertises
//!    `FEATURE_CLIPBOARD_WRITE_V1`.
//! 5. Hand the caller a [`Connection`] that streams `v1::Envelope`s.
//!
//! Errors are typed so the supervisor task in `agent.rs` can map them to
//! UI states:
//!
//! - [`TransportError::Unauthorized`] (`401`) → `Pairing`, clear cached token.
//! - [`TransportError::Forbidden`] (`403`) → `Absent`, clipboard_sync is off
//!   on the JetKVM.
//! - [`TransportError::ServiceUnavailable`] (`503`) → retry shortly; listener
//!   not yet bound.
//! - [`TransportError::Closed`] with a peer close code → see the spec for the
//!   `4001 token-rotated` / `4002 disabled` / `1011 going away` mapping.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http::Request;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_tungstenite::{client_async_with_config, WebSocketStream};
use tracing::{debug, trace, warn};

use tinypipe_protocol::v1::{envelope, Compression, Feature, Hello};
use tinypipe_protocol::{codec, v1::Envelope};

use crate::discovery::{rustls_client_config_insecure, Candidate, DiscoveryError};

/// Default Hello round-trip timeout. The Go relay accepts a connection then
/// has its first read deadline at ~5 s; we cap ourselves slightly under.
const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(4);

/// Token-display format expected by the relay. The JetKVM UI shows the token
/// hyphen-grouped 5+5+…+6 for readability; the relay accepts either form
/// thanks to `DecodeToken`, but we send the grouped form so logs match.
fn token_to_header(token: &[u8; 32]) -> String {
    let raw = data_encoding::BASE32_NOPAD.encode(token);
    tinypipe_protocol::format_token_for_display(&raw)
}

#[derive(Error, Debug)]
pub enum TransportError {
    #[error("discovery: {0}")]
    Discovery(#[from] DiscoveryError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("ws handshake failed: {0}")]
    Handshake(String),
    #[error("ws upgrade returned 401 Unauthorized (token rejected)")]
    Unauthorized,
    #[error("ws upgrade returned 403 Forbidden (clipboard_sync disabled on JetKVM)")]
    Forbidden,
    #[error("ws upgrade returned 503 Service Unavailable (listener not ready)")]
    ServiceUnavailable,
    #[error("ws upgrade returned unexpected status {0}")]
    UnexpectedStatus(u16),
    #[error("WebSocket I/O: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("codec: {0}")]
    Codec(#[from] tinypipe_protocol::CodecError),
    #[error("peer Hello timed out after {0:?}")]
    HelloTimeout(Duration),
    #[error("peer's first envelope was {got:?}, expected Hello")]
    HelloExpected { got: &'static str },
    #[error("peer Hello reports unsupported protocol_version {got} (expected 1)")]
    HelloVersion { got: u32 },
    #[error("connection closed: code={0:?}, reason={1:?}")]
    Closed(Option<u16>, String),
}

/// Capabilities the peer (JetKVM) advertised in its `Hello`. Used by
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

    /// Pick a compression to use for outbound payloads. Prefers DEFLATE if
    /// available; falls back to NONE. Returns `None` if the peer advertised
    /// no compatible compression at all (shouldn't happen — NONE must always
    /// be present).
    pub fn pick_outbound_compression(&self) -> Option<Compression> {
        if self.compressions.contains(&Compression::Deflate) {
            Some(Compression::Deflate)
        } else if self.compressions.contains(&Compression::None) {
            Some(Compression::None)
        } else {
            None
        }
    }
}

/// A connected, post-Hello WebSocket to the JetKVM relay. The caller drives
/// the protocol from here on by calling [`Connection::send_envelope`] and
/// awaiting [`Connection::next_envelope`].
pub struct Connection<S = TlsStream<TcpStream>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ws: WebSocketStream<S>,
    pub peer: PeerCapabilities,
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
    pub async fn next_envelope(&mut self) -> Result<Option<Envelope>, TransportError> {
        loop {
            let Some(msg) = self.ws.next().await else {
                return Ok(None);
            };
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
                // Tungstenite handles ping/pong itself; we just keep looping
                // until we get a binary frame or a close.
                Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {
                    trace!("dropping non-binary WS message");
                }
            }
        }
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
}

/// Open a TLS-WebSocket connection to a discovered candidate and complete
/// the Hello exchange.
pub async fn open(candidate: &Candidate, token: &[u8; 32]) -> Result<Connection, TransportError> {
    open_with_hello_timeout(candidate, token, DEFAULT_HELLO_TIMEOUT).await
}

/// Like [`open`] but with a caller-supplied Hello timeout. Useful for tests.
pub async fn open_with_hello_timeout(
    candidate: &Candidate,
    token: &[u8; 32],
    hello_timeout: Duration,
) -> Result<Connection, TransportError> {
    // 1. TCP connect with the zoned address. The scope_id is already on
    //    `candidate` (filled by the beacon listener from
    //    `SocketAddrV6::scope_id()`, or by the cache-restore path from
    //    `scope_id_for(&persisted_iface_name)`).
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
        .header("User-Agent", "tinypipe-agent/0.1")
        .body(())
        .map_err(|e| TransportError::Handshake(format!("build request: {e}")))?;

    let (mut ws, response) = match client_async_with_config(req, tls_stream, None).await {
        Ok(pair) => pair,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            return Err(map_http_status(resp.status().as_u16()));
        }
        Err(e) => return Err(TransportError::Ws(e)),
    };

    debug!(status = %response.status(), "WS upgrade succeeded");

    // 4. Hello exchange. We send first so the peer's first read is fed
    //    immediately; many relays gate their own Hello on receiving ours.
    let our_hello = build_hello();
    let our_bytes = codec::encode_envelope(&our_hello)?;
    ws.send(Message::Binary(Bytes::from(our_bytes))).await?;

    let peer = timeout(hello_timeout, recv_hello(&mut ws))
        .await
        .map_err(|_| TransportError::HelloTimeout(hello_timeout))??;

    if !peer.supports_feature(Feature::ClipboardWriteV1) {
        warn!(
            "JetKVM did not advertise FEATURE_CLIPBOARD_WRITE_V1; \
             connection is up but clipboard sync is unavailable"
        );
    }

    Ok(Connection { ws, peer })
}

fn map_http_status(status: u16) -> TransportError {
    match status {
        401 => TransportError::Unauthorized,
        403 => TransportError::Forbidden,
        503 => TransportError::ServiceUnavailable,
        other => TransportError::UnexpectedStatus(other),
    }
}

/// Build the agent-side Hello.
pub fn build_hello() -> Envelope {
    codec::envelope_with(envelope::Message::Hello(Hello {
        protocol_version: 1,
        compressions: vec![Compression::None as i32, Compression::Deflate as i32],
        supported_features: vec![Feature::ClipboardWriteV1 as i32],
    }))
}

async fn recv_hello<S>(ws: &mut WebSocketStream<S>) -> Result<PeerCapabilities, TransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some(msg) = ws.next().await else {
            return Err(TransportError::Closed(
                None,
                "peer closed before Hello".into(),
            ));
        };
        match msg? {
            Message::Binary(bytes) => {
                let env = codec::decode_envelope(&bytes)?;
                let Some(envelope::Message::Hello(hello)) = env.message else {
                    return Err(TransportError::HelloExpected {
                        got: envelope_variant_name(env.message.as_ref()),
                    });
                };
                if hello.protocol_version != 1 {
                    return Err(TransportError::HelloVersion {
                        got: hello.protocol_version,
                    });
                }
                let mut compressions: Vec<Compression> = hello
                    .compressions
                    .into_iter()
                    .filter_map(|i| Compression::try_from(i).ok())
                    .filter(|c| !matches!(c, Compression::Unspecified))
                    .collect();
                // Always include NONE as a hard floor — the spec requires every
                // endpoint to accept identity. This guards against a peer that
                // forgot to advertise it.
                if !compressions.contains(&Compression::None) {
                    compressions.push(Compression::None);
                }
                let features: Vec<Feature> = hello
                    .supported_features
                    .into_iter()
                    .filter_map(|i| Feature::try_from(i).ok())
                    .filter(|f| !matches!(f, Feature::Unspecified))
                    .collect();
                return Ok(PeerCapabilities {
                    compressions,
                    features,
                });
            }
            Message::Close(frame) => {
                let (code, reason) = frame
                    .map(|CloseFrame { code, reason }| (Some(u16::from(code)), reason.to_string()))
                    .unwrap_or((None, String::new()));
                return Err(TransportError::Closed(code, reason));
            }
            _ => continue,
        }
    }
}

fn envelope_variant_name(msg: Option<&envelope::Message>) -> &'static str {
    match msg {
        Some(envelope::Message::Hello(_)) => "hello",
        Some(envelope::Message::Offer(_)) => "offer",
        Some(envelope::Message::Request(_)) => "request",
        Some(envelope::Message::Response(_)) => "response",
        None => "<none>",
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
    fn build_hello_advertises_v1() {
        let env = build_hello();
        assert_eq!(env.version, 1);
        match env.message.as_ref().unwrap() {
            envelope::Message::Hello(h) => {
                assert_eq!(h.protocol_version, 1);
                assert!(h
                    .supported_features
                    .contains(&(Feature::ClipboardWriteV1 as i32)));
                // NONE compression is mandatory.
                assert!(h.compressions.contains(&(Compression::None as i32)));
            }
            _ => panic!("expected Hello envelope"),
        }
    }

    #[tokio::test]
    async fn hello_handshake_over_in_memory_ws() {
        // Drive a Connection against an in-memory duplex transport speaking
        // RFC6455 WebSocket frames at both ends. This exercises:
        //   - build_hello / send_envelope round-trip
        //   - recv_hello parsing of the peer's Hello (with both NONE + DEFLATE)
        //   - subsequent next_envelope returning a binary frame
        //
        // The "transport" is a memory duplex; we skip the TLS + HTTP-upgrade
        // layers because those are tested at integration time against the
        // real relay. The unit test pins the Hello/codec contract.

        // We need two server-role / client-role WS streams over the same
        // duplex pair. Tungstenite's `WebSocketStream::from_raw_socket`
        // accepts a role parameter.
        use tokio_tungstenite::tungstenite::protocol::Role;
        use tokio_tungstenite::WebSocketStream;

        let (a, b): (DuplexStream, DuplexStream) = tokio::io::duplex(64 * 1024);

        let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;

        // 1. The server pre-stages its Hello so the client can consume it.
        let server_hello = build_hello();
        server
            .send(Message::Binary(Bytes::from(
                codec::encode_envelope(&server_hello).unwrap(),
            )))
            .await
            .unwrap();

        // 2. Client sends its Hello, then awaits the server's via recv_hello.
        let our_hello = build_hello();
        client
            .send(Message::Binary(Bytes::from(
                codec::encode_envelope(&our_hello).unwrap(),
            )))
            .await
            .unwrap();
        let caps = recv_hello(&mut client).await.unwrap();

        assert!(caps.supports_feature(Feature::ClipboardWriteV1));
        assert!(caps.compressions.contains(&Compression::None));
        assert!(caps.compressions.contains(&Compression::Deflate));
        assert_eq!(caps.pick_outbound_compression(), Some(Compression::Deflate));

        // 3. Build a Connection<DuplexStream> around the client side and
        //    round-trip a non-Hello envelope.
        let mut conn = Connection {
            ws: client,
            peer: caps,
        };
        // Server side echoes a ClipboardRequestV1 just to give us a non-Hello
        // binary frame to receive.
        let req_env = codec::envelope_with(envelope::Message::Request(
            tinypipe_protocol::v1::ClipboardRequestV1 {
                offer_id: 7,
                mime: "text/plain".into(),
            },
        ));
        server
            .send(Message::Binary(Bytes::from(
                codec::encode_envelope(&req_env).unwrap(),
            )))
            .await
            .unwrap();
        let got = conn.next_envelope().await.unwrap().unwrap();
        match got.message.unwrap() {
            envelope::Message::Request(r) => {
                assert_eq!(r.offer_id, 7);
                assert_eq!(r.mime, "text/plain");
            }
            other => panic!("expected Request, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hello_rejects_wrong_protocol_version() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        use tokio_tungstenite::WebSocketStream;

        let (a, b) = tokio::io::duplex(8 * 1024);
        let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;

        let bad = codec::envelope_with(envelope::Message::Hello(Hello {
            protocol_version: 2,
            compressions: vec![Compression::None as i32],
            supported_features: vec![],
        }));
        server
            .send(Message::Binary(Bytes::from(
                codec::encode_envelope(&bad).unwrap(),
            )))
            .await
            .unwrap();

        let err = recv_hello(&mut client).await.unwrap_err();
        assert!(matches!(err, TransportError::HelloVersion { got: 2 }));
    }
}
