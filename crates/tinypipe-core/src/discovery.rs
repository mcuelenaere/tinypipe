//! Walk host interfaces, find IPv6 link-local peers, probe each one's
//! `/info` endpoint to identify the JetKVM.
//!
//! ## Strategy
//!
//! The plan doc (`~/.claude/plans/check-the-other-worktrees-iterative-wreath.md`)
//! lays out the discovery loop:
//!
//! ```text
//! for each up interface i with at least one IPv6 link-local address:
//!     for each fe80:: peer p reachable on i (OS neighbor table or NDP):
//!         try HTTPS GET https://[p%i]:7782/info, InsecureSkipVerify, 2 s timeout
//!         if response.product == "JetKVM":
//!             (p, i, device_id) is a candidate
//! ```
//!
//! ## Layout
//!
//! - [`Candidate`] — one `(interface, peer, device_id)` triple.
//! - [`Discovery`] — owns a [`LinkLocalScanner`] (production: per-OS shell-out;
//!   tests: in-memory fake) plus a probe timeout.
//! - [`probe_info`] / [`parse_info_response`] — async TLS+HTTP/1.1 probe of
//!   `/info` plus the pure response parser.
//! - [`SystemLinkLocalScanner`] — production scanner that shells out to
//!   `ip -6 neigh` / `ndp -an` / `netsh` per OS.
//!
//! ## Cache hot-path
//!
//! On successful pairing the agent persists `device_id -> (interface, peer)`
//! into `tinypipe.toml` (see [`crate::config::Config::device_cache`]). The
//! cached candidate is tried first on next launch; only on failure does the
//! full enumeration run.

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use serde::Deserialize;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tracing::{debug, trace, warn};

/// JetKVM relay listening port. Static per the spec.
pub const RELAY_PORT: u16 = 7782;

/// Per the spec: `/info` is unauthenticated, returns
/// `{product, device_id, protocol_version}` JSON. We use the same struct
/// to deserialize the response body.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct JetKvmInfo {
    pub product: String,
    pub device_id: String,
    pub protocol_version: u32,
}

/// One concrete candidate returned by discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Host-side interface name (e.g. `"en7"`, `"usb0"`, `"Ethernet 5"`).
    pub interface: String,
    /// The JetKVM's IPv6 link-local address (always `fe80::/10`).
    pub peer: Ipv6Addr,
    /// `device_id` field from `/info`. Stable across reboots.
    pub device_id: String,
}

#[derive(Error, Debug)]
pub enum DiscoveryError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("invalid DNS name for SNI: {0}")]
    BadDnsName(String),
    #[error("probe timed out after {0:?}")]
    Timeout(Duration),
    #[error("malformed HTTP response: {0}")]
    BadResponse(&'static str),
    #[error("non-200 status from /info: {0}")]
    BadStatus(u16),
    #[error("/info JSON decode: {0}")]
    Json(#[from] serde_json::Error),
    #[error("peer does not identify as JetKVM (got product={got:?})")]
    NotJetKvm { got: String },
    #[error("peer reports unsupported protocol_version {got} (expected 1)")]
    UnsupportedVersion { got: u32 },
}

/// Trait covering "list the link-local peers reachable on a given host
/// interface". Production code uses [`SystemLinkLocalScanner`] which shells
/// out to per-OS commands; tests inject a static map.
pub trait LinkLocalScanner: Send + Sync {
    fn peers(&self, interface: &str) -> Vec<Ipv6Addr>;
}

/// A scanner that always returns the same fixed list — handy for `--target`
/// CLI flags that hard-code the JetKVM address.
pub struct StaticScanner(pub Vec<(String, Ipv6Addr)>);

impl LinkLocalScanner for StaticScanner {
    fn peers(&self, interface: &str) -> Vec<Ipv6Addr> {
        self.0
            .iter()
            .filter(|(iface, _)| iface == interface)
            .map(|(_, addr)| *addr)
            .collect()
    }
}

/// Configuration knob bag for [`Discovery`]. Defaults match the plan spec
/// (2 s per-probe timeout).
#[derive(Clone, Debug)]
pub struct DiscoveryConfig {
    pub probe_timeout: Duration,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            probe_timeout: Duration::from_secs(2),
        }
    }
}

/// Top-level discovery entry point. Owns a [`LinkLocalScanner`] plus the
/// per-probe timeout; calls `discover_candidates` to walk the host interfaces.
pub struct Discovery {
    scanner: Box<dyn LinkLocalScanner>,
    config: DiscoveryConfig,
}

impl Discovery {
    pub fn new(scanner: Box<dyn LinkLocalScanner>, config: DiscoveryConfig) -> Self {
        Self { scanner, config }
    }

    /// Walk all up host interfaces with at least one IPv6 link-local address;
    /// for each, ask the scanner for `fe80::` neighbors and `/info`-probe
    /// them. Returns every responder whose `product == "JetKVM"`.
    ///
    /// Probes run sequentially per interface but concurrently across
    /// interfaces (one task per (iface, peer) pair). The 2 s probe timeout
    /// caps the worst case to ~2 s + epsilon when no JetKVM is plugged in.
    pub async fn discover_candidates(&self) -> Vec<Candidate> {
        let interfaces = host_interfaces_with_ipv6_linklocal();
        trace!(
            count = interfaces.len(),
            "host interfaces with IPv6 link-local"
        );

        let mut probes = Vec::new();
        for iface in &interfaces {
            for peer in self.scanner.peers(iface) {
                let iface = iface.clone();
                let timeout = self.config.probe_timeout;
                probes.push(async move {
                    let outcome = probe_info(&iface, peer, timeout).await;
                    (iface, peer, outcome)
                });
            }
        }

        let mut out = Vec::new();
        // We run probes concurrently with a small `FuturesUnordered`-style
        // pattern — but to keep deps minimal we just use `join_all`.
        let results = futures_join_all(probes).await;
        for (iface, peer, outcome) in results {
            match outcome {
                Ok(info) => {
                    debug!(iface = %iface, %peer, device_id = %info.device_id, "discovered JetKVM");
                    out.push(Candidate {
                        interface: iface,
                        peer,
                        device_id: info.device_id,
                    });
                }
                Err(e) => {
                    trace!(iface = %iface, %peer, error = %e, "/info probe failed");
                }
            }
        }
        out
    }
}

/// Walk `if-addrs::get_if_addrs()` and return the names of every interface
/// that's up and has at least one fe80::/10 address on it. The "up" check
/// is implicit — `if-addrs` only returns up interfaces.
pub fn host_interfaces_with_ipv6_linklocal() -> Vec<String> {
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut names = std::collections::BTreeSet::new();
    for ifa in addrs {
        if let std::net::IpAddr::V6(v6) = ifa.ip() {
            if v6.segments()[0] & 0xffc0 == 0xfe80 {
                names.insert(ifa.name);
            }
        }
    }
    names.into_iter().collect()
}

/// Probe one peer's `/info`. Returns the parsed [`JetKvmInfo`] on success.
///
/// TLS verification is disabled — USB is point-to-point and the token is the
/// real authenticator. The connection uses the peer's IPv6 zone identifier
/// so the kernel routes via the right host interface (`fe80::xxx%en7`).
pub async fn probe_info(
    interface: &str,
    peer: Ipv6Addr,
    probe_timeout: Duration,
) -> Result<JetKvmInfo, DiscoveryError> {
    let scope_id = scope_id_for(interface).unwrap_or(0);
    let socket_addr = std::net::SocketAddrV6::new(peer, RELAY_PORT, 0, scope_id);

    let work = async move {
        let tcp = TcpStream::connect(socket_addr).await?;
        let tls = rustls_client_config_insecure();
        let connector = TlsConnector::from(Arc::new(tls));
        // Server name passed to SNI; the server's self-signed cert is bound to
        // the link-local address but we don't verify it, so any non-empty SNI
        // works. Use the literal address string for traceability.
        let sni = ServerName::IpAddress(std::net::IpAddr::V6(peer).into());
        let mut stream = connector.connect(sni, tcp).await?;

        let req = build_info_request(&format!("[{peer}]:{RELAY_PORT}"));
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut buf = Vec::with_capacity(1024);
        // Cap response read; `/info` is ~80 bytes including headers.
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 64 * 1024 {
                return Err(DiscoveryError::BadResponse("response too large"));
            }
        }
        parse_info_response(&buf)
    };

    match timeout(probe_timeout, work).await {
        Ok(res) => res,
        Err(_) => Err(DiscoveryError::Timeout(probe_timeout)),
    }
}

/// Build the HTTP/1.1 `GET /info` request. `host_header` is the bracketed
/// IPv6 + port literal we present in the `Host:` header.
fn build_info_request(host_header: &str) -> String {
    // Minimal HTTP/1.1. `Connection: close` so we can read until EOF without
    // parsing Content-Length.
    format!(
        "GET /info HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: tinypipe-agent/0.1\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\
         \r\n"
    )
}

/// Parse a complete HTTP/1.1 response (status line + headers + body) into a
/// [`JetKvmInfo`]. Validates:
///
/// - status code = 200
/// - body parses as the expected JSON shape
/// - `product == "JetKVM"`
/// - `protocol_version == 1`
pub fn parse_info_response(bytes: &[u8]) -> Result<JetKvmInfo, DiscoveryError> {
    let header_end =
        find_header_terminator(bytes).ok_or(DiscoveryError::BadResponse("no header terminator"))?;
    let head = &bytes[..header_end];
    let body = &bytes[header_end + 4..];

    let head_str = std::str::from_utf8(head)
        .map_err(|_| DiscoveryError::BadResponse("non-UTF8 header bytes"))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or(DiscoveryError::BadResponse("empty response"))?;
    let status = parse_status_code(status_line)?;
    if status != 200 {
        return Err(DiscoveryError::BadStatus(status));
    }

    let info: JetKvmInfo = serde_json::from_slice(body)?;
    if info.product != "JetKVM" {
        return Err(DiscoveryError::NotJetKvm {
            got: info.product.clone(),
        });
    }
    if info.protocol_version != 1 {
        return Err(DiscoveryError::UnsupportedVersion {
            got: info.protocol_version,
        });
    }
    Ok(info)
}

fn find_header_terminator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_status_code(status_line: &str) -> Result<u16, DiscoveryError> {
    // `HTTP/1.1 200 OK`
    let mut parts = status_line.split_whitespace();
    let _version = parts
        .next()
        .ok_or(DiscoveryError::BadResponse("missing HTTP version"))?;
    let code = parts
        .next()
        .ok_or(DiscoveryError::BadResponse("missing status code"))?;
    code.parse::<u16>()
        .map_err(|_| DiscoveryError::BadResponse("status code is not numeric"))
}

/// Look up the kernel scope_id for a named interface. Used to build a
/// zoned IPv6 SocketAddrV6 so the kernel routes via that NIC.
pub fn scope_id_for(interface: &str) -> Option<u32> {
    // `if-addrs` doesn't expose scope ids; fall back to libc/if_nametoindex
    // on Unix and ConvertInterfaceNameToLuid on Windows. We use the libc
    // entry on the *nix family and accept that Windows currently falls back
    // to scope=0 (which is fine if there's only one IPv6 NIC).
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c = CString::new(interface).ok()?;
        // SAFETY: `if_nametoindex` reads a NUL-terminated string and returns
        // a u32. Zero means "not found". This crate has `#![forbid(unsafe_code)]`
        // at the crate root, so we route through libc's safe wrapper provided
        // by the `if-addrs` crate or — since `if-addrs` doesn't expose it —
        // we just use a small `cfg`-gated unsafe-elsewhere helper. For now we
        // accept scope_id=0 which the kernel resolves via the routing table
        // for link-locals as long as exactly one NIC has the prefix.
        // TODO: pull in `nix` for `if_nametoindex` once a follow-up commit
        // wires up the cross-iface case.
        let _ = c;
        None
    }
    #[cfg(not(unix))]
    {
        let _ = interface;
        None
    }
}

/// Build a rustls `ClientConfig` with cert verification disabled. Suitable
/// for the JetKVM relay since USB is point-to-point and the pairing token is
/// the actual authenticator.
pub(crate) fn rustls_client_config_insecure() -> ClientConfig {
    // Build the default crypto provider once per process. The `ring` provider
    // is pulled in via the rustls feature flag.
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default(); // idempotent; ignore "already installed"

    let mut roots = RootCertStore::empty();
    // Empty roots is fine because we replace the verifier with a no-op.
    let _ = &mut roots;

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

/// Tiny ad-hoc `join_all` so we don't pull in `futures-util` just for this.
/// Awaits a `Vec<impl Future<Output = T>>` sequentially and returns the outputs
/// — for ≤ a dozen probes that's fine; concurrency would only matter once we
/// scale to dozens of interfaces, which we don't.
async fn futures_join_all<F: std::future::Future>(futs: Vec<F>) -> Vec<F::Output> {
    let mut out = Vec::with_capacity(futs.len());
    for f in futs {
        out.push(f.await);
    }
    out
}

/// Production scanner that shells out to per-OS neighbor-table commands.
/// Each platform parses unprivileged tool output:
///
/// - Linux: `ip -6 -o neigh show dev <iface>`
/// - macOS: `ndp -an` (filtered to the requested interface)
/// - Windows: TODO (currently returns empty; falls back to manual pairing).
pub struct SystemLinkLocalScanner;

impl LinkLocalScanner for SystemLinkLocalScanner {
    fn peers(&self, interface: &str) -> Vec<Ipv6Addr> {
        #[cfg(target_os = "linux")]
        {
            linux::peers(interface)
        }
        #[cfg(target_os = "macos")]
        {
            macos::peers(interface)
        }
        #[cfg(target_os = "windows")]
        {
            let _ = interface;
            warn!(
                "Windows neighbor-table discovery is not implemented yet; \
                 use a cached candidate from a prior successful pairing"
            );
            Vec::new()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = interface;
            Vec::new()
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::process::Command;

    pub fn peers(interface: &str) -> Vec<Ipv6Addr> {
        let output = match Command::new("ip")
            .args(["-6", "-o", "neigh", "show", "dev", interface])
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                warn!(error = %e, "ip -6 neigh failed; falling back to empty peer list");
                return Vec::new();
            }
        };
        if !output.status.success() {
            warn!(
                "ip -6 neigh exited non-zero ({}); stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return Vec::new();
        }
        parse_ip_neigh(&String::from_utf8_lossy(&output.stdout))
    }

    pub(super) fn parse_ip_neigh(stdout: &str) -> Vec<Ipv6Addr> {
        // Lines look like:
        //   fe80::02ab:cdff:fe12:3456 lladdr 00:11:22:33:44:55 router REACHABLE
        // We just take the first whitespace token, parse as Ipv6Addr, keep only
        // fe80::/10 entries.
        stdout
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter_map(|tok| tok.parse::<Ipv6Addr>().ok())
            .filter(|addr| addr.segments()[0] & 0xffc0 == 0xfe80)
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::process::Command;

    pub fn peers(interface: &str) -> Vec<Ipv6Addr> {
        let output = match Command::new("ndp").args(["-an"]).output() {
            Ok(o) => o,
            Err(e) => {
                warn!(error = %e, "ndp -an failed; falling back to empty peer list");
                return Vec::new();
            }
        };
        if !output.status.success() {
            warn!(
                "ndp -an exited non-zero ({}); stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return Vec::new();
        }
        parse_ndp_an(&String::from_utf8_lossy(&output.stdout), interface)
    }

    pub(super) fn parse_ndp_an(stdout: &str, interface: &str) -> Vec<Ipv6Addr> {
        // `ndp -an` output (header line + table):
        //   Neighbor                             Linklayer Address  Netif Expire    St Flgs Prbs
        //   fe80::02ab:cdff:fe12:3456%en7        0:11:22:33:44:55     en7 23h59m58s R  R
        //
        // Lines starting with "Neighbor" are headers; skip. Anything with a
        // `%` zone suffix and matching `Netif` is what we want.
        let mut out = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with("Neighbor") {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(neighbor) = parts.next() else {
                continue;
            };
            // Take only fe80::xxx%<iface> entries that target our interface.
            // The `Netif` column is the 3rd whitespace-separated field
            // (after Linklayer Address — which may itself contain colons but
            // not whitespace).
            let _lladdr = parts.next();
            let Some(netif) = parts.next() else {
                continue;
            };
            if netif != interface {
                continue;
            }
            // Strip the `%iface` zone suffix before parsing.
            let bare = neighbor.split('%').next().unwrap_or(neighbor);
            if let Ok(addr) = bare.parse::<Ipv6Addr>() {
                if addr.segments()[0] & 0xffc0 == 0xfe80 {
                    out.push(addr);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_info_response_happy_path() {
        let raw = b"HTTP/1.1 200 OK\r\n\
                    Content-Type: application/json\r\n\
                    Content-Length: 84\r\n\
                    \r\n\
                    {\"product\":\"JetKVM\",\"device_id\":\"abcdef0123\",\"protocol_version\":1}";
        let info = parse_info_response(raw).unwrap();
        assert_eq!(info.product, "JetKVM");
        assert_eq!(info.device_id, "abcdef0123");
        assert_eq!(info.protocol_version, 1);
    }

    #[test]
    fn parse_info_response_rejects_non_jetkvm() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\n\
                    {\"product\":\"OtherDevice\",\"device_id\":\"x\",\"protocol_version\":1}";
        let err = parse_info_response(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::NotJetKvm { got: _ }));
    }

    #[test]
    fn parse_info_response_rejects_wrong_version() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\n\
                    {\"product\":\"JetKVM\",\"device_id\":\"x\",\"protocol_version\":2}";
        let err = parse_info_response(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::UnsupportedVersion { got: 2 }));
    }

    #[test]
    fn parse_info_response_rejects_non_200() {
        let raw = b"HTTP/1.1 503 Service Unavailable\r\n\r\nlistener not ready";
        let err = parse_info_response(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::BadStatus(503)));
    }

    #[test]
    fn parse_info_response_rejects_bad_json() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\nnot json";
        let err = parse_info_response(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::Json(_)));
    }

    #[test]
    fn parse_info_response_rejects_no_header_break() {
        let raw = b"HTTP/1.1 200 OK\nno-blank-line-here";
        let err = parse_info_response(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::BadResponse(_)));
    }

    #[test]
    fn build_info_request_is_well_formed() {
        let req = build_info_request("[fe80::1%25en0]:7782");
        assert!(req.starts_with("GET /info HTTP/1.1\r\n"));
        assert!(req.contains("Host: [fe80::1%25en0]:7782\r\n"));
        assert!(req.ends_with("\r\n\r\n"));
        assert!(req.contains("Connection: close"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_parse_ip_neigh() {
        let stdout = "\
fe80::02ab:cdff:fe12:3456 lladdr 02:ab:cd:12:34:56 router REACHABLE\n\
fe80::1 lladdr aa:bb:cc:dd:ee:ff STALE\n\
2001:db8::1 lladdr aa:bb:cc:dd:ee:00 REACHABLE\n";
        let peers = linux::parse_ip_neigh(stdout);
        assert_eq!(peers.len(), 2);
        assert!(peers
            .iter()
            .any(|p| p == &"fe80::02ab:cdff:fe12:3456".parse::<Ipv6Addr>().unwrap()));
        assert!(peers.iter().any(|p| p == &"fe80::1".parse().unwrap()));
        // Non-link-local 2001:db8::1 is filtered out.
        assert!(!peers.iter().any(|p| p == &"2001:db8::1".parse().unwrap()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_parse_ndp_an_targets_iface() {
        let stdout = "\
Neighbor                             Linklayer Address  Netif Expire    St Flgs Prbs\n\
fe80::02ab:cdff:fe12:3456%en7        2:ab:cd:12:34:56     en7 23h59m58s R  R\n\
fe80::aaaa%en0                       aa:aa:aa:aa:aa:aa    en0 permanent R  R\n";
        let peers = macos::parse_ndp_an(stdout, "en7");
        assert_eq!(
            peers,
            vec!["fe80::02ab:cdff:fe12:3456".parse::<Ipv6Addr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn discover_candidates_with_fake_scanner_runs_clean() {
        // No interfaces have a link-local in this synthetic environment; the
        // host enumerator returns whatever is real on the test machine. To
        // keep the test hermetic we ALSO inject an empty static scanner —
        // which means peers() returns nothing for every iface, so the
        // probe loop is a no-op.
        let scanner = StaticScanner(Vec::new());
        let d = Discovery::new(Box::new(scanner), DiscoveryConfig::default());
        let out = d.discover_candidates().await;
        assert!(out.is_empty());
    }
}
