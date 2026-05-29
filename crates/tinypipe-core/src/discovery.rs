//! Discovery primitives shared across platform backends.
//!
//! See [`tinypipe-protocol/docs/discovery.md`](../../../tinypipe-protocol/docs/discovery.md)
//! for the authoritative spec.
//!
//! ## How discovery works
//!
//! JetKVM advertises a Bonjour/mDNS service on its USB-Ethernet interface:
//!
//! - Service type: `_jetkvm-agent._tcp.local`
//! - Instance name: `<device_id>._jetkvm-agent._tcp.local`
//! - SRV target port: 7782 (the agent relay's TCP port)
//! - TXT records: `device_id=<hex>`, `protocol_version=1`
//! - Resolved address: IPv6 link-local on the USB-Ethernet interface
//!
//! Browsing is implemented per-platform so each can use the OS's native
//! mDNS responder — important on macOS (where the Application Firewall
//! whitelists `mDNSResponder` but blocks raw multicast UDP receive) and
//! on Windows for the same reason. Linux uses an in-process Rust crate
//! (`mdns-sd`) because no equivalent firewall gate exists there.
//!
//! - **macOS**: Swift `Discovery` (lower-level `DNSServiceBrowse` /
//!   `DNSServiceResolve` / `DNSServiceGetAddrInfo` via the `dnssd`
//!   system module — same `mDNSResponder` daemon `NWBrowser` uses,
//!   but with direct access to the resolved IPv6 + interface index
//!   without a wasted TCP probe). Pushes resolved instances into the
//!   agent's candidate channel via `AgentHandle::add_candidate`.
//! - **Linux**: in-process `mdns-sd` browser, spawned from
//!   [`Agent::start`].
//! - **Windows**: WinRT `Windows.Networking.ServiceDiscovery.Dnssd`
//!   browser, spawned from [`Agent::start`].
//!
//! This module owns just the cross-platform pieces:
//!
//! - [`Candidate`] — one `(scope_id, peer, device_id, tcp_port)` tuple.
//! - [`scope_id_for`] / [`if_indextoname`] — interface index ↔ name
//!   conversion for the persistence + log boundaries (the runtime hot
//!   path uses scope ids directly).
//! - [`is_usb_link_local`] — `fe80::/10` filter for dropping advertisements
//!   that resolved to a non-USB interface (the JetKVM-side responder is
//!   meant to be scoped to `usb0` only, but defensive filtering is cheap).
//! - [`rustls_client_config_insecure`] — TLS config with the cert
//!   verifier replaced by a no-op (USB is point-to-point; the token is
//!   the authenticator).

use std::net::Ipv6Addr;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use thiserror::Error;

/// One concrete candidate built from a received mDNS advertisement.
///
/// Carries `scope_id: u32` rather than an interface name string because
/// the outbound TCP `connect()` wants a scope id, not a name — and every
/// platform's mDNS API surfaces the scope id (or the interface index it
/// maps from) at resolution time. The name-resolution helpers
/// ([`if_indextoname`] / [`scope_id_for`]) are only used at persistence /
/// log boundaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Kernel-assigned scope id of the receiving interface. Used directly
    /// by `transport::open` to build a zoned `SocketAddrV6` for the TCP
    /// connect. Not stable across reboots / USB re-plug, so we never
    /// persist it.
    pub scope_id: u32,
    /// JetKVM's IPv6 link-local address. Always `fe80::/10`.
    pub peer: Ipv6Addr,
    /// `device_id` from the TXT records. Stable across reboots; used as
    /// the keychain account key.
    pub device_id: String,
    /// TCP port the relay listens on (also from the SRV record — usually
    /// 7782, but we read what the device tells us).
    pub tcp_port: u16,
}

#[derive(Error, Debug)]
pub enum DiscoveryError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
}

// ─── Address filter ────────────────────────────────────────────────────────

/// `true` iff `addr` is in `fe80::/10` (IPv6 link-local).
///
/// Used by every backend to drop advertisements that resolved to a
/// globally-routable address — those come from the JetKVM's LAN/Wi-Fi
/// side, where the agent relay isn't listening. The USB-Ethernet side
/// has only link-local addresses by design.
pub fn is_usb_link_local(addr: &Ipv6Addr) -> bool {
    addr.segments()[0] & 0xffc0 == 0xfe80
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
/// index. Used by log lines to surface which NIC a candidate landed on.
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
    fn is_usb_link_local_matches_fe80_slash_10() {
        assert!(is_usb_link_local(&"fe80::1".parse().unwrap()));
        assert!(is_usb_link_local(
            &"fe80::02ab:cdff:fe12:3456".parse().unwrap()
        ));
        assert!(is_usb_link_local(&"febf::1".parse().unwrap())); // last in /10
        assert!(!is_usb_link_local(&"fec0::1".parse().unwrap()));
        assert!(!is_usb_link_local(&"2001:db8::1".parse().unwrap()));
        assert!(!is_usb_link_local(&"::1".parse().unwrap()));
        assert!(!is_usb_link_local(&"ff02::1".parse().unwrap()));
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
