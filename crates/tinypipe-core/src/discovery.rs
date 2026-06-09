//! Cross-platform discovery primitives shared by the agent runtime and
//! every platform backend.
//!
//! Per-platform mDNS browsing lives outside this module — each backend
//! drives its OS-native responder (macOS / Windows to satisfy their
//! application firewalls, which whitelist `mDNSResponder` but block raw
//! multicast UDP receive; Linux via the in-process `mdns-sd` crate). What
//! is genuinely cross-platform, and lives here, is the small surface every
//! backend funnels resolved advertisements through:
//!
//! - [`Candidate`] — one `(scope_id, peer, device_id, tcp_port)` tuple,
//!   the unit a backend pushes into the agent supervisor.
//! - [`is_usb_link_local`] — `fe80::/10` filter for dropping advertisements
//!   that resolved to a non-USB interface (the device-side responder is
//!   meant to be scoped to `usb0` only, but defensive filtering is cheap).
//!
//! See [`tinypipe-protocol/docs/discovery.md`](../../../tinypipe-protocol/docs/discovery.md)
//! for the authoritative spec.

use std::net::Ipv6Addr;

/// One concrete candidate built from a received mDNS advertisement.
///
/// Carries `scope_id: u32` rather than an interface name string because
/// the outbound TCP `connect()` wants a scope id, not a name — and every
/// platform's mDNS API surfaces the scope id (or the interface index it
/// maps from) at resolution time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Kernel-assigned scope id of the receiving interface. Used directly
    /// by `transport::open` to build a zoned `SocketAddrV6` for the TCP
    /// connect. Not stable across reboots / USB re-plug, so we never
    /// persist it.
    pub scope_id: u32,
    /// The KVM device's IPv6 link-local address. Always `fe80::/10`.
    pub peer: Ipv6Addr,
    /// `device_id` from the TXT records. Stable across reboots; used as
    /// the keychain account key.
    pub device_id: String,
    /// TCP port the relay listens on (also from the SRV record — usually
    /// 7782, but we read what the device tells us).
    pub tcp_port: u16,
}

// ─── Address filter ────────────────────────────────────────────────────────

/// `true` iff `addr` is in `fe80::/10` (IPv6 link-local).
///
/// Used by every backend to drop advertisements that resolved to a
/// globally-routable address — those come from the device's LAN/Wi-Fi
/// side, where the relay isn't listening. The USB-Ethernet side has
/// only link-local addresses by design.
pub fn is_usb_link_local(addr: &Ipv6Addr) -> bool {
    addr.segments()[0] & 0xffc0 == 0xfe80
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
}
