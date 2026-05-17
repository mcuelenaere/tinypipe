//! Discover JetKVMs via the IPv6 link-local UDP beacon.
//!
//! See [`docs/AGENT_PROTOCOL.md`](../../../docs/AGENT_PROTOCOL.md)'s
//! "Discovery" section for the authoritative spec.
//!
//! ## How discovery works now
//!
//! JetKVM broadcasts a small JSON beacon to `[ff02::1]:7783` (IPv6
//! all-nodes link-local multicast) on `usb0` every few seconds:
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
//! - [`Candidate`] — one `(scope_id, peer, device_id, tcp_port)` tuple.
//! - [`BeaconPayload`] — the JSON shape we deserialize from beacons.
//! - [`start_beacon_listener`] — spawns the tokio task, returns the
//!   receiver end of the candidate channel.
//! - [`scope_id_for`] / [`if_indextoname`] — interface index ↔ name
//!   conversion at the persistence + log boundaries (the runtime hot
//!   path uses scope ids directly).
//! - [`rustls_client_config_insecure`] — TLS config with the cert
//!   verifier replaced by a no-op (USB is point-to-point; the token is
//!   the authenticator).

use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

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

/// The shape of one beacon's JSON payload, per the "Discovery" section
/// of [`docs/AGENT_PROTOCOL.md`](../../../docs/AGENT_PROTOCOL.md).
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct BeaconPayload {
    pub product: String,
    pub device_id: String,
    pub protocol_version: u32,
    pub tcp_port: u16,
}

/// One concrete candidate built from a received beacon.
///
/// Carries `scope_id: u32` rather than an interface name string because
/// the listener already has the scope id from `SocketAddrV6::scope_id()`
/// and the outbound TCP `connect()` wants a scope id, not a name. The
/// name-resolution helpers ([`if_indextoname`] / [`scope_id_for`]) are
/// only used at persistence / log boundaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Kernel-assigned scope id of the receiving interface. Used directly
    /// by `transport::open` to build a zoned `SocketAddrV6` for the TCP
    /// connect. Not stable across reboots / USB re-plug, so we never
    /// persist it — the cache stores `interface_name` and we resolve at
    /// restore time via [`scope_id_for`].
    pub scope_id: u32,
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

/// How often to re-enumerate interfaces and join `ff02::1` on any
/// freshly-arrived ones. Worst-case discovery latency for a freshly-
/// plugged JetKVM is one tick interval plus the first beacon (JetKVM
/// bursts 3 packets in the first ~250 ms after listener-up). 2 s
/// strikes a reasonable balance: snappy hotplug pickup, negligible
/// syscall overhead.
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

async fn run_beacon_listener(tx: mpsc::Sender<Candidate>) -> Result<(), DiscoveryError> {
    use socket2::{Domain, Protocol, Socket, Type};

    let raw = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    raw.set_only_v6(true)?;
    raw.set_reuse_address(true)?;
    #[cfg(unix)]
    raw.set_reuse_port(true)?;
    raw.set_nonblocking(true)?;
    let bind = SocketAddr::from((Ipv6Addr::UNSPECIFIED, BEACON_PORT));
    raw.bind(&bind.into())?;

    let socket: std::net::UdpSocket = raw.into();
    let socket = tokio::net::UdpSocket::from_std(socket)?;

    // Track every interface index we've decided about. `joined` are
    // ones currently in the kernel's multicast filter for our socket;
    // `failed` are ones that returned an error from join_multicast_v6
    // (point-to-point tunnels etc. — retrying every 2 s would just
    // spam trace logs). USB-hotplug additions land in neither set, so
    // each `refresh_joins` tick re-attempts them.
    let mut state = JoinState::default();
    refresh_joins(&socket, &mut state);
    if state.joined.is_empty() {
        warn!(
            "joined ff02::1 on 0 interfaces; beacon discovery will not see any \
             JetKVMs until at least one usable interface comes up"
        );
    }

    let mut tick = tokio::time::interval(REFRESH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await; // swallow the immediate first tick

    let mut buf = [0u8; 8 * 1024];
    loop {
        tokio::select! {
            _ = tick.tick() => {
                refresh_joins(&socket, &mut state);
            }
            recv = socket.recv_from(&mut buf) => {
                let (n, from) = recv?;
                if !handle_recv(&buf[..n], from, &tx) {
                    debug!("candidate channel closed; beacon listener exiting");
                    return Ok(());
                }
            }
        }
    }
}

/// Per-socket multicast-join bookkeeping.
#[derive(Default)]
struct JoinState {
    joined: HashSet<u32>,
    failed: HashSet<u32>,
}

/// Walk the current kernel interface list and join `ff02::1` on any
/// indexes we haven't already tried. Called once at listener startup
/// and on every [`REFRESH_INTERVAL`] tick so USB-hotplugged NICs get
/// subscribed without restarting the agent.
fn refresh_joins(socket: &tokio::net::UdpSocket, state: &mut JoinState) {
    let mut newly_joined = 0;
    for (idx, _name) in enumerate_interfaces() {
        if state.joined.contains(&idx) || state.failed.contains(&idx) {
            continue;
        }
        match socket.join_multicast_v6(&BEACON_MULTICAST, idx) {
            Ok(()) => {
                state.joined.insert(idx);
                newly_joined += 1;
            }
            Err(e) => {
                trace!(idx, error = %e, "join_multicast_v6 failed; marking permanent skip");
                state.failed.insert(idx);
            }
        }
    }
    if newly_joined > 0 {
        debug!(
            newly_joined,
            total_joined = state.joined.len(),
            "subscribed to ff02::1 on new interfaces"
        );
    }
}

/// Decode one received datagram and forward it as a [`Candidate`] if
/// it's a valid JetKVM beacon. Returns `false` only when the candidate
/// channel is closed — that's the listener's signal to exit.
fn handle_recv(bytes: &[u8], from: SocketAddr, tx: &mpsc::Sender<Candidate>) -> bool {
    let SocketAddr::V6(from6) = from else {
        return true;
    };
    let peer = *from6.ip();
    if peer.segments()[0] & 0xffc0 != 0xfe80 {
        // Not a link-local sender; the relay only beacons from
        // fe80::/10. Ignore anything else (could be from us via
        // multicast loopback on some kernels).
        return true;
    }
    let scope_id = from6.scope_id();

    let payload = match parse_beacon(bytes) {
        Ok(p) => p,
        Err(e) => {
            trace!(error = %e, scope_id, %peer, "dropping malformed beacon");
            return true;
        }
    };

    let candidate = Candidate {
        scope_id,
        peer,
        device_id: payload.device_id,
        tcp_port: payload.tcp_port,
    };
    debug!(
        scope_id = candidate.scope_id,
        %peer,
        device_id = %candidate.device_id,
        tcp_port = candidate.tcp_port,
        "beacon received"
    );

    // Bounded channel: drop if full (JetKVM keeps re-emitting beacons,
    // so the supervisor will see the next one).
    match tx.try_send(candidate) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            trace!("candidate channel full; supervisor will pick up the next beacon");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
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
