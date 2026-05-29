# JetKVM host-agent ↔ client wire protocol

This document specifies the protocol spoken between a **host-side clipboard agent** (running on the target OS the JetKVM is plugged into) and a **JetKVM client** (the web frontend in this repo today; native clients tomorrow). The JetKVM device in the middle is a transparent byte relay — it authenticates the agent at the WebSocket-upgrade boundary, then forwards every binary frame in both directions without parsing them. Both endpoints implement this spec; the relay does not.

The byte-exact layout is defined by [`agent.proto`](../crates/tinypipe-protocol/proto/agent.proto). This document covers the **semantics** — when to send each message, how to interpret it, and how the protocol evolves over time.

> **Vendored.** This file mirrors `ui/src/utils/agentProtocol/AGENT_PROTOCOL.md` from the JetKVM repo. The JetKVM tree is the source of truth — refresh this copy when the upstream spec changes.

---

## Transport

- **Each WebSocket binary frame** carries one serialized `Envelope` (proto3, package `jetkvm.agent.v1`).
- The WebSocket itself lives between agent and JetKVM (over TLS on CDC-NCM); a separate WebRTC data channel labelled `host_bridge` carries the same bytes between JetKVM and the JetKVM client. The relay copies bytes verbatim between the two transports, so the protocol described here is end-to-end between agent and client.
- Frame size cap: **8 MiB.** The relay closes the WS with code `1009 Message Too Big` on any oversize frame. Endpoints SHOULD self-enforce well below this cap; sending an offer with too much inline data is misbehaviour the relay can't gracefully report through the application layer.

## Discovery

JetKVM advertises its agent endpoint via **unsolicited DNS-SD (Bonjour) mDNS announcements**, sent only on `usb0`. A burst on listener-up gets the entry into caches within ~1 s of plug-in; thereafter announcements refresh every 60 s while the listener is running. A goodbye burst (TTL=0) on listener-down retracts the entry immediately, so toggling `clipboard_sync` off, NCM rebinds, and process shutdown all clear caches promptly.

| Property        | Value                                                                         |
| --------------- | ----------------------------------------------------------------------------- |
| Service type    | `_jetkvm-agent._tcp.local`                                                    |
| Instance name   | `<device_id>._jetkvm-agent._tcp.local`                                        |
| SRV target host | `<device_id>-agent.local.`                                                    |
| SRV port        | `7782`                                                                        |
| AAAA records    | JetKVM-side `usb0` link-local (`fe80::<eui64-of-dev-mac>`)                    |
| TXT             | `device_id=<id>`, `protocol_version=1`                                        |
| Interface scope | `usb0` only — packets sent with `IPV6_MULTICAST_IF=usb0` and hop limit 1      |
| Send cadence    | burst of 3 (~250 ms apart) on start, then every 60 s; goodbye (TTL=0) on stop |
| Record TTL      | 120 s — entry expires within ~2 min after an unplug even if goodbye is lost   |

**Why `usb0`-only**: the relay listens on `[<usb-link-local>%usb0]:7782` and isn't reachable from any other interface, so advertising on Wi-Fi / Ethernet / WAN would direct hosts on the same LAN as the JetKVM to a port that doesn't answer. The transport is intentionally point-to-point over USB (the token authenticates because no MITM is physically possible there); wider advertisement would be wrong on principle.

**Send-only, not a responder.** JetKVM does NOT listen on `[*]:5353` for mDNS queries. The device runs another mDNS responder (`pion/mdns`) on every interface for the device's main `jetkvm-<id>.local` hostname; running a second responder bound to usb0 alongside that one is unsound on Linux, because the kernel delivers multicast packets to every socket joined to `ff02::fb` regardless of which interface each joined on. The usb0-scoped responder would still receive eth0 queries and reply via the eth0 default route, leaking the advertisement onto the LAN. Send-only sidesteps that entirely — there's no listener to receive a leaked query in the first place. The 60 s re-announce cadence is well under the 120 s TTL, so caches stay fresh without a query/response round-trip.

**Why a service-specific SRV target** (`<device_id>-agent.local.` rather than the shared `jetkvm-<id>.local`): the rest of the JetKVM advertises `jetkvm-<id>.local` on eth0 via the device's main mDNS responder. Using a distinct hostname for the agent service ensures AAAA records returned from a usb0-side browse can't be confused with eth0 records when a JetKVM happens to share a LAN with the agent's host.

**Agent browse pattern.** Standard DNS-SD on every platform:

```
dns-sd -B _jetkvm-agent._tcp           # macOS
avahi-browse -rt _jetkvm-agent._tcp    # Linux (with avahi-daemon)
```

Programmatically (mirrors `NWBrowser(for: .bonjour(type:domain:))` on Apple platforms or `mdns-sd` / `astro-dnssd` in Rust):

1. Browse `_jetkvm-agent._tcp.local` → receive one or more `(instance_name, interface)` tuples.
2. Resolve each instance → get SRV + TXT. SRV gives `<host>.local`, port 7782; TXT gives `device_id` and `protocol_version`.
3. Resolve `<host>.local` → AAAA → `fe80::<eui64>`. The receive interface of the mDNS response is the zone to use.
4. Connect to `https://[<host-ip>%<recv-iface>]:7782/agent` with the stored token.

Steps 2–3 are bundled into one call by most DNS-SD libraries (e.g. `mdns-sd`'s `ServiceEvent::ServiceResolved` yields `ServiceInfo` with addresses + port + TXT already populated).

**No auth on the advertisement.** The TXT only carries `device_id` and `protocol_version` — same shape as `/info` returns unauthenticated. A hostile process spoofing the advertisement can at worst point an agent at a wrong address, which fails token verification at WS upgrade.

**Caching.** After a successful pairing, agents SHOULD persist `device_id → (interface name, last-known link-local)`. On subsequent launches, try the cached `[ip%iface]:7782/agent` directly; only fall back to mDNS browse when that connect fails.

**Why mDNS instead of a custom UDP beacon**: corporate-managed firewalls (notably macOS Application Firewall in "block all incoming connections" mode) reject raw multicast UDP on non-whitelisted ports but exempt `mDNSResponder`. Using DNS-SD lets discovery work in those environments without per-host firewall configuration. Standard tooling (`dns-sd`, `avahi-browse`) also makes the advertisement visible during dev/debug.

The `/info` HTTP endpoint remains as a kick-the-tires endpoint — agents that already know a candidate address may probe `/info` to confirm before WS upgrade. The mDNS advertisement is the discovery hint.

## Envelope

```
message Envelope {
  uint32 version = 1;       // = 1 for v1
  oneof message {
    Hello               hello    = 2;
    ClipboardOfferV1    offer    = 3;
    ClipboardRequestV1  request  = 4;
    ClipboardResponseV1 response = 5;
  }
}
```

Receivers MUST reject any envelope whose `version` is not `1` by closing the WebSocket with code `1002 Protocol Error`. A future v2 wire will use a different value so v1 endpoints fast-fail.

## Hello

`Hello` announces what compression algorithms the sender can **decode** and which features it supports. The dance is **client-initiated**: the client (web UI on the JetKVM's WebRTC `host_bridge`) sends its `Hello` first; the agent responds with its own `Hello` on the same WS. The agent MUST NOT send `Hello` on WS-open — the WS sits idle until a client engages.

```
message Hello {
  uint32              protocol_version   = 1;
  repeated Compression compressions      = 2;
  repeated Feature     supported_features = 3;
}
```

Rules:

- `protocol_version` is `1` in v1; same value as the envelope's `version` byte. It's carried redundantly to support a v2 endpoint negotiating down to v1 with a v1 peer.
- `compressions` is the list of algorithms this sender can DECODE. Senders MUST include `COMPRESSION_NONE` and SHOULD include `COMPRESSION_DEFLATE`. Senders MUST NOT use a compression the peer did not advertise.
- `supported_features` gates optional message types. v1 endpoints MUST include `FEATURE_CLIPBOARD_WRITE_V1`, which enables `ClipboardOfferV1` / `ClipboardRequestV1` / `ClipboardResponseV1`.
- The agent MUST reply to **every** inbound `Hello` from the client with its own `Hello` on the same WS. The relay forwards WS frames byte-for-byte and never tells the agent when a client connects or disconnects, so subsequent `Hello`s on a single WS may come from a brand-new client whose view of the agent's capabilities is still empty; the agent has no way to distinguish "duplicate Hello from the same client" from "first Hello from a new client".
- Either side MAY send `ClipboardOfferV1` immediately after sending its own `Hello` — receiving the peer's `Hello` is required only for picking compressions and gating feature-specific messages.
- Receivers MUST tolerate unknown enum values in `compressions` and `supported_features` (proto3 preserves them as numerics). Unknown values are simply not selected.

## Clipboard write — push and pull

Clipboard events are advertised as **offers**. The receiver chooses which representations to actually fetch (mirroring the W3C Async Clipboard API's `getType(mime)` model). Small payloads ride inline with the offer so common-case text doesn't pay a round trip.

### ClipboardOfferV1

```
message ClipboardOfferV1 {
  uint32          offer_id = 1;
  repeated Format formats  = 2;

  message Format {
    string mime = 1;
    oneof body {
      InlineData inline    = 2;
      uint64     size_hint = 3;
    }
  }

  message InlineData {
    Compression compression = 1;
    bytes       data        = 2;
  }
}
```

- `offer_id` is monotonic per sender per WS connection, starting at 1. Each new offer implicitly invalidates the sender's previous offer; receivers MUST track the latest `offer_id` they've seen and discard responses for older offers.
- `formats` lists the representations available for this clipboard event. Senders SHOULD include at least one inlined representation when a useful preview fits — typically a small `text/plain` even when richer formats are also offered.
- Inline-vs-fetch policy: a sender SHOULD inline a `Format` (via `InlineData`) when the post-compression byte count is ≤ **64 KiB**; above that, set `size_hint` and wait for a `ClipboardRequestV1`. Receivers MUST handle both shapes — there is no protocol-mandated threshold.
- Empty-but-present clipboard: an `InlineData` with `compression = COMPRESSION_NONE` and `data = ""` represents an empty clipboard, distinct from "not advertised."

### ClipboardRequestV1

```
message ClipboardRequestV1 {
  uint32 offer_id = 1;
  string mime     = 2;
}
```

- Sent by the receiver of an offer to pull one specific non-inlined representation.
- MUST NOT be sent for a representation that was already inlined.
- Receivers MAY issue multiple requests against the same `offer_id` (one per non-inline mime they want).

### ClipboardResponseV1

```
message ClipboardResponseV1 {
  uint32      offer_id    = 1;
  string      mime        = 2;
  Status      status      = 3;
  Compression compression = 4;  // meaningful only when status == STATUS_OK
  bytes       data        = 5;  // present only when status == STATUS_OK

  enum Status {
    STATUS_UNSPECIFIED = 0;
    STATUS_OK          = 1;
    STATUS_UNAVAILABLE = 2;  // offer expired / format gone
    STATUS_TOO_LARGE   = 3;  // would exceed the relay's 8 MiB frame cap
    STATUS_ERROR       = 4;  // sender-side failure (opaque)
  }
}
```

- Exactly one `ClipboardResponseV1` per `ClipboardRequestV1`. If the request can't be honored, `status` is non-OK and the trailing `compression` / `data` fields MUST be absent.
- Senders MUST NOT produce a response whose serialized envelope would exceed 8 MiB — return `STATUS_TOO_LARGE` instead of attempting and getting the relay to slam the door.
- `STATUS_UNAVAILABLE` is the expected outcome when the user moves on and copies something new between offer and request (a newer offer_id has been sent).

## MIME handling

The frontend's only path to deliver clipboard content into the user's browser-side clipboard is the [Async Clipboard API](https://developer.mozilla.org/en-US/docs/Web/API/Clipboard/write), which restricts MIMEs to:

- Mandatory: `text/plain`, `text/html`, `image/png`
- Optional: `text/uri-list`, `image/svg+xml`
- Custom: any MIME prefixed with the literal `"web "` (the trailing space is part of the prefix), e.g. `"web text/markdown"`

Anything outside that set causes `ClipboardItem` construction to throw. **The host agent is responsible for normalizing native clipboard data into this MIME set on the wire** before sending. A non-exhaustive mapping by platform:

| Source               | Native identifier               | Wire MIME                                                                                                                                    |
| -------------------- | ------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| macOS (NSPasteboard) | `public.utf8-plain-text` UTI    | `text/plain;charset=utf-8`                                                                                                                   |
|                      | `public.html`                   | `text/html`                                                                                                                                  |
|                      | `public.png`                    | `image/png`                                                                                                                                  |
|                      | `public.url`                    | `text/uri-list`                                                                                                                              |
|                      | other UTIs                      | drop, or use `"web ..."` literal                                                                                                             |
| Windows              | `CF_UNICODETEXT`                | `text/plain;charset=utf-8` (UTF-16 → UTF-8 transcode)                                                                                        |
|                      | `CF_HTML` registered format     | `text/html` (strip the `Version:1.0 StartHTML:...` preamble; emit only the fragment between `<!--StartFragment-->` and `<!--EndFragment-->`) |
|                      | `CF_DIB`                        | optionally re-encode to `image/png`                                                                                                          |
| Linux X11            | `UTF8_STRING` atom              | `text/plain;charset=utf-8`                                                                                                                   |
|                      | `text/plain;charset=utf-8` atom | same, verbatim                                                                                                                               |
|                      | `text/html`, `image/png` atoms  | same, verbatim                                                                                                                               |
| Linux Wayland        | offers MIMEs natively           | use as-is if in our set, else drop / `"web ..."`                                                                                             |

The agent MUST NOT sync the X11 `PRIMARY` selection (middle-click "select-to-copy") — only `CLIPBOARD` is synced, to avoid sync floods.

Frontend implementations validate inbound MIMEs through `isAsyncClipboardMime` (in `index.ts`) and silently drop representations that wouldn't pass `ClipboardItem` construction.

## Compression

| Enum value            | Algorithm       | Notes                                                                                                                                      |
| --------------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `COMPRESSION_NONE`    | none / identity | MUST be supported by every v1 implementation                                                                                               |
| `COMPRESSION_DEFLATE` | raw RFC 1951    | SHOULD be supported. No zlib wrapper, no gzip header. Matches Go's `compress/flate` and the browser's `DecompressionStream("deflate-raw")` |

Per-representation policy:

- The sender picks per representation. Typical heuristic: deflate `text/*` ≥ 256 bytes; leave images and other already-compressed bytes uncompressed.
- Senders MUST NOT use a compression algorithm the peer's `Hello.compressions` didn't advertise.
- A receiver that gets a response with an unknown `compression` enum value (proto3 surfaces these as numerics) returns/treats it as `STATUS_ERROR` for that representation. Other representations in the same exchange are unaffected.

## Connection lifecycle

```
WS upgrade succeeds
        │
        ▼
WS sits idle (modulo pings) until a client engages
        │
        ▼
client ships its Hello → agent replies with its Hello
        │
        ▼
clipboard events flow as Offer / Request / Response
        │
        ▼
either side closes the WS, OR the JetKVM relay forces a close
(1002 protocol error, 1009 message too big, 4001 token rotated,
 4002 clipboard_sync disabled, 1011 going away when superseded
 by another agent)
```

Application-defined close codes the relay may emit:

| Code   | Meaning                                                                    |
| ------ | -------------------------------------------------------------------------- |
| `4001` | Token rotated server-side; agent must fetch the new token and re-handshake |
| `4002` | `clipboard_sync` toggle turned off                                         |

## Versioning

- **Wire version.** `Envelope.version` is `1` in v1. A breaking change to the framing or transport (extremely unlikely) bumps this to `2`. v1 endpoints reject `version != 1` with WS close `1002`.
- **Per-feature version.** Each enum value in `Feature` is a specific version of a specific feature. v2 of an existing feature (e.g. `FEATURE_CLIPBOARD_WRITE_V2`) is a _new_ enum value alongside `_V1`, never a reuse. Both sides advertise every version they support; senders pick the highest mutual version. Receivers that don't see a feature in the peer's hello MUST NOT send messages gated by it.
- **Additive proto changes.** Adding fields to existing messages uses new proto field numbers per standard proto3 versioning. Both ends silently skip unknown fields.
- **Enum extension.** New `Compression` or `Status` enum values are forward-compatible — proto3 preserves unknown numerics, and the negotiation pattern (`Hello.compressions`) prevents senders from using values the receiver wouldn't understand.
