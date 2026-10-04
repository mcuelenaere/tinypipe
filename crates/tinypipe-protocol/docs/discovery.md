# Discovery

The KVM device advertises its relay endpoint via **unsolicited DNS-SD (Bonjour) mDNS announcements**, sent only on `usb0`. A burst on listener-up gets the entry into caches within ~1 s of plug-in; thereafter announcements refresh every 60 s while the listener is running. A goodbye burst (TTL=0) on listener-down retracts the entry immediately, so toggling `clipboard_sync` off, NCM rebinds, and process shutdown all clear caches promptly.

| Property        | Value                                                                         |
| --------------- | ----------------------------------------------------------------------------- |
| Service type    | `_tinypipe-relay._tcp.local`                                                  |
| Instance name   | `<device_id>._tinypipe-relay._tcp.local`                                      |
| SRV target host | `<device_id>-agent.local.`                                                    |
| SRV port        | `7782`                                                                        |
| AAAA records    | device-side `usb0` link-local (`fe80::<eui64-of-dev-mac>`)                    |
| TXT             | `device_id=<id>` (1–64 chars of `[A-Za-z0-9._-]`), `protocol_version=1`      |
| Interface scope | `usb0` only — `IPV6_MULTICAST_IF=usb0`; hop limit 255 (RFC 6762 §11)          |
| Send cadence    | burst of 3 (~250 ms apart) on start, then every 60 s; goodbye (TTL=0) on stop |
| Record TTL      | 120 s — entry expires within ~2 min after an unplug even if goodbye is lost   |

**Why `usb0`-only**: the relay listens on `[<usb-link-local>%usb0]:7782` and isn't reachable from any other interface, so advertising on Wi-Fi / Ethernet / WAN would direct hosts on the same LAN as the device to a port that doesn't answer. The transport is intentionally point-to-point over USB; wider advertisement would be wrong on principle.

**Why the `device_id` format is restricted**: agents show it in the prompt that asks their user whether to allow the device, and key their per-device secrets by it. Arriving unauthenticated, it must not carry newlines or bidi controls that could dress up that prompt. Agents drop advertisements whose `device_id` breaks the rule.

**Send-only, not a responder.** The device does NOT listen on `[*]:5353` for mDNS queries. Most KVM devices already run an mDNS responder on every interface for their main hostname (JetKVM, for example, runs `pion/mdns` for `jetkvm-<id>.local`); running a second responder bound to usb0 alongside it is unsound on Linux, because the kernel delivers multicast packets to every socket joined to `ff02::fb` regardless of which interface each joined on. The usb0-scoped responder would still receive eth0 queries and reply via the eth0 default route, leaking the advertisement onto the LAN. Send-only sidesteps that entirely — there's no listener to receive a leaked query in the first place. The 60 s re-announce cadence is well under the 120 s TTL, so caches stay fresh without a query/response round-trip.

**Why a service-specific SRV target** (`<device_id>-agent.local.` rather than the device's main hostname): the device typically advertises its main hostname (e.g. `jetkvm-<id>.local`) on eth0 via its own mDNS responder. Using a distinct hostname for the relay service ensures AAAA records returned from a usb0-side browse can't be confused with eth0 records when the device happens to share a LAN with the agent's host.

**Agent browse pattern.** Standard DNS-SD on every platform:

```
dns-sd -B _tinypipe-relay._tcp           # macOS
avahi-browse -rt _tinypipe-relay._tcp    # Linux (with avahi-daemon)
```

Programmatically (mirrors `NWBrowser(for: .bonjour(type:domain:))` on Apple platforms or `mdns-sd` / `astro-dnssd` in Rust):

1. Browse `_tinypipe-relay._tcp.local` → receive one or more `(instance_name, interface)` tuples.
2. Resolve each instance → get SRV + TXT. SRV gives `<host>.local`, port 7782; TXT gives `device_id` and `protocol_version`.
3. Resolve `<host>.local` → AAAA → `fe80::<eui64>`. The receive interface of the mDNS response is the zone to use.
4. If the user hasn't allowed this `device_id` yet, ask them — showing the id, the MAC encoded in the link-local address (the device derives it EUI-64-style), and the receiving interface. Then connect to `https://[<host-ip>%<recv-iface>]:7782/agent`.

Steps 2–3 are bundled into one call by most DNS-SD libraries (e.g. `mdns-sd`'s `ServiceEvent::ServiceResolved` yields `ServiceInfo` with addresses + port + TXT already populated).

**No auth on the advertisement.** The TXT only carries `device_id` and `protocol_version` — same shape as `/info` returns unauthenticated. The agent's defences sit elsewhere: it connects only to devices its user allowed, and holds each one to the TLS certificate it pinned the first time (see [transport.md](transport.md#authentication)). A spoofed advertisement for an unknown id gets a prompt the user can decline; one that reuses an allowed id fails the certificate check.

**Caching.** Once the user has allowed a device, agents SHOULD persist `device_id → (interface name, last-known link-local)`. On subsequent launches, try the cached `[ip%iface]:7782/agent` directly; only fall back to mDNS browse when that connect fails.

**Why mDNS instead of a custom UDP beacon**: corporate-managed firewalls (notably macOS Application Firewall in "block all incoming connections" mode) reject raw multicast UDP on non-whitelisted ports but exempt `mDNSResponder`. Using DNS-SD lets discovery work in those environments without per-host firewall configuration. Standard tooling (`dns-sd`, `avahi-browse`) also makes the advertisement visible during dev/debug.

The `/info` HTTP endpoint remains as a kick-the-tires endpoint — agents that already know a candidate address may probe `/info` to confirm before WS upgrade. The mDNS advertisement is the discovery hint.
