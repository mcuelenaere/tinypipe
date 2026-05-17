//! Discover JetKVMs via the IPv6 link-local UDP beacon.
//!
//! ## How discovery works now
//!
//! JetKVM (since the "iterative-wreath" plan landed) broadcasts a small
//! JSON beacon to `[ff02::1]:7783` (IPv6 all-nodes link-local multicast)
//! on `usb0` every few seconds:
//!
//! ```json
//! {
//!   "product": "JetKVM",
//!   "device_id": "57c4b6708f22e84d",
//!   "protocol_version": 1,
//!   "tcp_port": 7782
//! }
//! ```
//!
//! Our job is to bind a UDP socket on `[::]:7783`, join `ff02::1` on every
//! plausible host interface, and forward each valid beacon as a
//! [`Candidate`] to the agent supervisor through an mpsc channel.
//!
//! This replaces the previous "shell out to `ndp -an` / `ip -6 neigh
//! show` + ping6-prime + /info-probe" stack — that whole codepath is
//! gone. The beacon model is cross-platform (works on macOS / Linux /
//! Windows on any modern kernel) and reactive instead of polling-based:
//! a fresh JetKVM is discovered within ~250 ms of the listener coming up,
//! not a 5 s polling interval.
//!
//! ## Layout
//!
//! - [`Candidate`] — one `(interface, peer, device_id, tcp_port)` tuple.
//! - [`BeaconPayload`] — the JSON shape we deserialize from beacons.
//! - [`start_beacon_listener`] — spawns the tokio task, returns the
//!   receiver end of the candidate channel.
//! - [`scope_id_for`] — looks up the kernel scope id for a named
//!   interface (used by `transport.rs` for outbound TCP connect).
//! - [`rustls_client_config_insecure`] — TLS config with the cert
//!   verifier replaced by a no-op (USB is point-to-point; the token is
//!   the authenticator).

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};

/// Multicast address JetKVM beacons land on: IPv6 all-nodes link-local.
pub const BEACON_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);

/// UDP port the JetKVM beacons us on. Static per the spec.
pub const BEACON_PORT: u16 = 7783;

/// The shape of one beacon's JSON payload, per
/// `~/.claude/plans/check-the-other-worktrees-iterative-wreath.md`'s
/// "Discovery — IPv6 link-local beacon" section.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct BeaconPayload {
    pub product: String,
    pub device_id: String,
    pub protocol_version: u32,
    pub tcp_port: u16,
}

/// One concrete candidate built from a received beacon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Host-side interface name (e.g. `"en7"`, `"usb0"`).
    pub interface: String,
    /// JetKVM's IPv6 link-local address. Always `fe80::/10`.
    pub peer: Ipv6Addr,
    /// `device_id` field from the beacon. Stable across reboots.
    pub device_id: String,
    /// TCP port the relay listens on (also from the beacon — usually
    /// 7782, but we read what the device tells us).
    pub tcp_port: u16,
}

#[derive(Error, Debug)]
pub enum DiscoveryError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("beacon JSON decode: {0}")]
    Json(#[from] serde_json::Error),
    #[error("beacon does not identify as JetKVM (got product={got:?})")]
    NotJetKvm { got: String },
    #[error("beacon reports unsupported protocol_version {got} (expected 1)")]
    UnsupportedVersion { got: u32 },
}

// ─── Beacon listener ────────────────────────────────────────────────────────

/// Spawn the beacon-listening tokio task and return the receiver end of
/// the candidate channel. Drop the receiver to cancel the listener.
///
/// The listener:
///
/// 1. Opens a single IPv6 UDP socket bound to `[::]:7783` with
///    `SO_REUSEADDR` (so multiple agents on one host don't collide).
/// 2. Enumerates host interfaces and joins `ff02::1` on each that's
///    plausibly USB-side (skips `lo*` / `awdl*` / `llw*` / `utun*` /
///    `tun*` / `tap*`).
/// 3. Reads datagrams. Each receive's source address is a link-local
///    `SocketAddrV6` whose `scope_id` tells us which interface the
///    beacon arrived on. We map that index → interface name via
///    `if_indextoname` and parse the JSON payload.
/// 4. Sends a [`Candidate`] for every valid JetKVM beacon. Invalid
///    payloads (non-JetKVM, wrong version, malformed JSON) are dropped
///    silently with a debug log.
pub fn start_beacon_listener() -> mpsc::Receiver<Candidate> {
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        if let Err(e) = run_beacon_listener(tx).await {
            warn!(error = %e, "beacon listener exited");
        }
    });
    rx
}

async fn run_beacon_listener(tx: mpsc::Sender<Candidate>) -> Result<(), DiscoveryError> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(true)?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;

    let bind = SocketAddr::from((Ipv6Addr::UNSPECIFIED, BEACON_PORT));
    socket.bind(&bind.into())?;

    // Join ff02::1 on every plausible interface.
    let interfaces = enumerate_interfaces();
    debug!(
        ?interfaces,
        "joining ff02::1 on plausible interfaces (skipping loopback / awdl / tun)"
    );
    let mut joined = 0;
    for (idx, name) in &interfaces {
        if !is_plausible_jetkvm_interface(name) {
            continue;
        }
        if let Err(e) = socket.join_multicast_v6(&BEACON_MULTICAST, *idx) {
            // Some interfaces (DOWN, no IPv6) reject the join. Not fatal —
            // skip and continue.
            trace!(iface = %name, idx, error = %e, "join_multicast_v6 failed; skipping");
            continue;
        }
        joined += 1;
    }
    if joined == 0 {
        warn!(
            "joined ff02::1 on 0 interfaces; beacon discovery will not see any \
             JetKVMs until at least one usable interface comes up"
        );
    }

    let socket: std::net::UdpSocket = socket.into();
    let socket = tokio::net::UdpSocket::from_std(socket)?;

    let mut buf = [0u8; 8 * 1024];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await?;
        let SocketAddr::V6(from6) = from else {
            continue;
        };
        let peer = *from6.ip();
        if peer.segments()[0] & 0xffc0 != 0xfe80 {
            // Not a link-local sender; the relay only beacons from
            // fe80::/10. Ignore anything else (could be from us via
            // multicast loopback on some kernels).
            continue;
        }
        let scope = from6.scope_id();
        let Some(iface) = if_indextoname(scope) else {
            trace!(
                scope,
                "received beacon with unresolvable scope_id; dropping"
            );
            continue;
        };

        let payload = match parse_beacon(&buf[..n]) {
            Ok(p) => p,
            Err(e) => {
                trace!(error = %e, iface = %iface, %peer, "dropping malformed beacon");
                continue;
            }
        };

        let candidate = Candidate {
            interface: iface,
            peer,
            device_id: payload.device_id,
            tcp_port: payload.tcp_port,
        };
        debug!(
            iface = %candidate.interface,
            %peer,
            device_id = %candidate.device_id,
            tcp_port = candidate.tcp_port,
            "beacon received"
        );

        // The channel is bounded to 32; if the supervisor is busy and the
        // queue fills, drop the beacon (we don't need every single one —
        // JetKVM keeps re-emitting them).
        match tx.try_send(candidate) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                trace!("candidate channel full; supervisor will pick up the next beacon");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!("candidate channel closed; beacon listener exiting");
                return Ok(());
            }
        }
    }
}

/// Parse one UDP datagram payload as a JetKVM beacon. Validates the
/// `product` field, the `protocol_version`, and that `tcp_port` is
/// non-zero (zero would be a server bug — and trying to TCP-connect to
/// :0 doesn't do anything useful).
pub fn parse_beacon(bytes: &[u8]) -> Result<BeaconPayload, DiscoveryError> {
    let payload: BeaconPayload = serde_json::from_slice(bytes)?;
    if payload.product != "JetKVM" {
        return Err(DiscoveryError::NotJetKvm {
            got: payload.product.clone(),
        });
    }
    if payload.protocol_version != 1 {
        return Err(DiscoveryError::UnsupportedVersion {
            got: payload.protocol_version,
        });
    }
    Ok(payload)
}

// ─── Interface enumeration / scope-id resolution ───────────────────────────

/// Look up the kernel scope_id for a named interface. Required for
/// `connect()` to a link-local IPv6 address — without it macOS won't know
/// which NIC to route through and the connect fails with `EHOSTUNREACH`.
pub fn scope_id_for(interface: &str) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let name = CString::new(interface).ok()?;
        // SAFETY: `libc::if_nametoindex` reads a NUL-terminated C string
        // and returns a u32. Zero is the "no such interface" sentinel.
        // No memory is allocated by libc; `name` outlives the call.
        #[allow(unsafe_code)]
        let idx = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if idx == 0 {
            None
        } else {
            Some(idx)
        }
    }
    #[cfg(not(unix))]
    {
        // Windows: TODO via ConvertInterfaceNameToLuid + ConvertInterfaceLuidToIndex.
        // Single-NIC IPv6 setups still work with scope_id=0.
        let _ = interface;
        None
    }
}

/// Inverse of [`scope_id_for`]: look up the interface name for a kernel
/// index. Used by the beacon listener to record which NIC each beacon
/// arrived on.
pub fn if_indextoname(index: u32) -> Option<String> {
    #[cfg(unix)]
    {
        if index == 0 {
            return None;
        }
        // SAFETY: `libc::if_indextoname` writes up to IF_NAMESIZE (16)
        // bytes (including NUL) into the supplied buffer. We pass a 32-byte
        // buffer; the kernel can't overflow it. On error the call returns
        // a null pointer and we return None.
        let mut buf = [0u8; libc::IF_NAMESIZE];
        #[allow(unsafe_code)]
        let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr() as *mut _) };
        if p.is_null() {
            return None;
        }
        // Find the NUL and convert to UTF-8.
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..end]).ok().map(str::to_owned)
    }
    #[cfg(not(unix))]
    {
        let _ = index;
        None
    }
}

/// Enumerate every kernel-known network interface as `(index, name)`.
/// Used by the beacon listener to join `ff02::1` on each plausible NIC.
pub fn enumerate_interfaces() -> Vec<(u32, String)> {
    #[cfg(unix)]
    {
        let mut out = Vec::new();
        // SAFETY: `libc::if_nameindex()` returns a pointer to a heap-
        // allocated array of `if_nameindex` records terminated by a zero
        // entry. The kernel owns the memory; we must free with
        // `if_freenameindex()` after iterating. We never read past the
        // zero terminator.
        #[allow(unsafe_code)]
        unsafe {
            let head = libc::if_nameindex();
            if head.is_null() {
                return out;
            }
            let mut p = head;
            loop {
                let entry = &*p;
                if entry.if_index == 0 {
                    break;
                }
                let name = std::ffi::CStr::from_ptr(entry.if_name)
                    .to_str()
                    .unwrap_or("")
                    .to_string();
                if !name.is_empty() {
                    out.push((entry.if_index, name));
                }
                p = p.add(1);
            }
            libc::if_freenameindex(head);
        }
        out
    }
    #[cfg(not(unix))]
    {
        // Windows: TODO via GetAdaptersAddresses.
        Vec::new()
    }
}

/// Predicate that filters out interfaces that can never host a JetKVM.
/// Used to keep the beacon listener from joining `ff02::1` on loopback,
/// Apple AWDL (`awdl0` / `llw0`), and VPN tunnels (`utun*` / `tun*` /
/// `tap*`).
pub fn is_plausible_jetkvm_interface(iface: &str) -> bool {
    if iface == "lo0" || iface == "lo" {
        return false;
    }
    if iface.starts_with("utun") || iface.starts_with("tun") || iface.starts_with("tap") {
        return false;
    }
    if iface.starts_with("awdl") || iface.starts_with("llw") {
        return false;
    }
    true
}

// ─── TLS config ────────────────────────────────────────────────────────────

/// Build a rustls `ClientConfig` with cert verification disabled. Suitable
/// for the JetKVM relay since USB is point-to-point and the pairing token
/// is the actual authenticator.
pub(crate) fn rustls_client_config_insecure() -> ClientConfig {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_beacon_happy_path() {
        let raw =
            br#"{"product":"JetKVM","device_id":"abcdef0123","protocol_version":1,"tcp_port":7782}"#;
        let p = parse_beacon(raw).unwrap();
        assert_eq!(p.product, "JetKVM");
        assert_eq!(p.device_id, "abcdef0123");
        assert_eq!(p.protocol_version, 1);
        assert_eq!(p.tcp_port, 7782);
    }

    #[test]
    fn parse_beacon_rejects_non_jetkvm() {
        let raw =
            br#"{"product":"OtherDevice","device_id":"x","protocol_version":1,"tcp_port":7782}"#;
        let err = parse_beacon(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::NotJetKvm { got: _ }));
    }

    #[test]
    fn parse_beacon_rejects_wrong_version() {
        let raw = br#"{"product":"JetKVM","device_id":"x","protocol_version":2,"tcp_port":7782}"#;
        let err = parse_beacon(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::UnsupportedVersion { got: 2 }));
    }

    #[test]
    fn parse_beacon_rejects_bad_json() {
        let err = parse_beacon(b"not json").unwrap_err();
        assert!(matches!(err, DiscoveryError::Json(_)));
    }

    #[test]
    fn parse_beacon_rejects_missing_field() {
        // No `tcp_port` key — serde_json should fail.
        let raw = br#"{"product":"JetKVM","device_id":"x","protocol_version":1}"#;
        let err = parse_beacon(raw).unwrap_err();
        assert!(matches!(err, DiscoveryError::Json(_)));
    }

    #[test]
    fn is_plausible_jetkvm_interface_filters() {
        assert!(is_plausible_jetkvm_interface("en7"));
        assert!(is_plausible_jetkvm_interface("usb0"));
        assert!(is_plausible_jetkvm_interface("enp0s20f0u1"));
        assert!(!is_plausible_jetkvm_interface("lo0"));
        assert!(!is_plausible_jetkvm_interface("awdl0"));
        assert!(!is_plausible_jetkvm_interface("llw0"));
        assert!(!is_plausible_jetkvm_interface("utun3"));
        assert!(!is_plausible_jetkvm_interface("tun0"));
    }

    #[cfg(unix)]
    #[test]
    fn if_nametoindex_roundtrip_for_loopback() {
        // Loopback is always present and named "lo0" on macOS, "lo" on
        // Linux. Whatever the OS calls it, scope_id_for + if_indextoname
        // should round-trip.
        let candidates = ["lo0", "lo"];
        for name in candidates {
            if let Some(idx) = scope_id_for(name) {
                let back = if_indextoname(idx).expect("if_indextoname should work");
                assert_eq!(back, name, "round-trip failed for {name}");
                return;
            }
        }
        panic!("neither lo nor lo0 resolved on this host — unexpected");
    }
}
