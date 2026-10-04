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
//! - [`valid_device_id`] / [`eui64_mac`] — vetting and describing a candidate
//!   before the user is asked whether to allow it.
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
    /// `device_id` from the TXT records. Stable across reboots; keys the
    /// device's keychain entries and is what the allow prompt names.
    pub device_id: String,
    /// TCP port the relay listens on (also from the SRV record — usually
    /// 7782, but we read what the device tells us).
    pub tcp_port: u16,
    /// Name of the local interface the advertisement arrived on (`en7`,
    /// `usb0`, …), shown in the allow prompt so a device answering over Wi-Fi
    /// stands out. Empty when the backend can't resolve it.
    pub interface: String,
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

/// `true` iff `id` is 1–64 characters of `[A-Za-z0-9._-]` (see
/// docs/discovery.md).
///
/// The id arrives in an unauthenticated TXT record, then lands in an allow
/// prompt and in keychain account names — so no newlines or bidi overrides to
/// spoof the prompt, and no `/` to collide with [`crate::secrets::pin_account`].
pub fn valid_device_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The MAC behind a modified-EUI-64 interface id (`…xx:xxff:fexx:xxxx`), as
/// `aa:bb:cc:dd:ee:ff`; `None` for any other address.
///
/// The spec has the device derive its usb0 link-local from its MAC this way,
/// so the prompt can show the MAC without asking the OS.
pub fn eui64_mac(addr: &Ipv6Addr) -> Option<String> {
    let o = addr.octets();
    if o[11] != 0xff || o[12] != 0xfe {
        return None;
    }
    let mac = [o[8] ^ 0x02, o[9], o[10], o[13], o[14], o[15]];
    Some(
        mac.iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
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

    #[test]
    fn valid_device_id_rejects_spoofing_characters() {
        assert!(valid_device_id("a1b2c3d4e5f6"));
        assert!(valid_device_id("jetkvm-01.test_2"));
        assert!(!valid_device_id(""));
        assert!(!valid_device_id("a\nb"));
        assert!(!valid_device_id("x/relay-pin"));
        assert!(!valid_device_id("evil\u{202e}gnp"));
        assert!(!valid_device_id(&"a".repeat(65)));
    }

    #[test]
    fn eui64_mac_recovers_the_mac() {
        // 02:ab:cd:12:34:56 → fe80::ab:cdff:fe12:3456 (U/L bit flipped).
        let addr: Ipv6Addr = "fe80::ab:cdff:fe12:3456".parse().unwrap();
        assert_eq!(eui64_mac(&addr).as_deref(), Some("02:ab:cd:12:34:56"));
        // A stable-privacy (RFC 7217) id has no MAC in it.
        assert_eq!(
            eui64_mac(&"fe80::1c2d:3e4f:5a6b:7c8d".parse().unwrap()),
            None
        );
    }
}
