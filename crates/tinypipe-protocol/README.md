# tinypipe-protocol

Proto3 schema and generated Rust bindings for the tinypipe host-agent ↔ client wire protocol. This crate is authoritative for the protocol — both the byte layout and the surrounding semantics.

The protocol is spoken between a **host-side agent** (`tinypipe`, running on the OS that's plugged into the KVM device) and a **KVM client** (the device's web UI, or a native client like Regi). The KVM device in the middle is a transparent byte relay — it authenticates the agent at the WebSocket upgrade boundary, then forwards every binary frame in both directions without parsing them. Both endpoints implement this spec; the relay does not. Any IP-KVM that implements the relay and the discovery advertisement works — no agent-side changes needed per device.

Two features ride the same transport, each gated by a `Feature` bit in the `Hello` handshake: **clipboard sync** (`FEATURE_CLIPBOARD_V1`, `ClipboardOffer`) and **drag-and-drop** (`FEATURE_DRAG_V1`, `DragOffer`/`DragEnd`). Both announce a `Payload` (a list of representations of one object) and pull the bytes over a shared forward-only **streaming layer** (`StreamOpen` → `StreamData…` → `StreamClose`). See [docs/transfer.md](docs/transfer.md).

## Topology

```
┌─────────────┐   mDNS DNS-SD    ┌─────────────┐                ┌──────────────┐
│ host agent  │ ←─── discover ── │ KVM device  │  WebRTC        │ KVM          │
│ (tinypipe)  │                  │ (relay)     │  host_bridge   │ client       │
│             │ ─── WS / TLS ──→ │             │ ←──────────→   │ (web/native) │
│             │ ←── opaque  ───→ │             │  opaque bytes  │              │
└─────────────┘                  └─────────────┘                └──────────────┘
                                       ▲
                                       │ relays bytes verbatim;
                                       │ never parses Envelopes
```

- The agent and the client are the endpoints. Everything in this spec is end-to-end between them.
- The relay's only protocol-aware step is authenticating the agent's bearer token at the WS upgrade. After that it copies bytes between the WS and the WebRTC data channel.

## End-to-end flow

1. **Discovery** — the KVM device announces `_tinypipe-relay._tcp.local` via unsolicited mDNS on its `usb0` link. The agent browses, resolves SRV+TXT+AAAA, and gets a `[fe80::…%usb0]:7782` address. See [docs/discovery.md](docs/discovery.md).
2. **WS upgrade** — agent opens `wss://[ip%iface]:7782/agent` with its bearer token. The relay authenticates and starts forwarding.
3. **Hello handshake** — the WS sits idle until a client engages on the other side of the relay. The client ships its `Hello` first; the agent replies with its own. See the comment on `Hello` in [proto/agent.proto](proto/agent.proto).
4. **Exchange** — either side announces content with a `ClipboardOffer` (clipboard sync) or `DragOffer` (drag-and-drop). Small representations ride inline on the offer; larger ones are pulled over the streaming layer (`StreamOpen` → `StreamData…` → `StreamClose`). Per-message semantics live on the proto; the streaming/compression/drag-lifecycle rules live in [docs/transfer.md](docs/transfer.md).
5. **Close** — either endpoint or the relay can close the WS. Close codes are listed in [docs/transport.md](docs/transport.md).

## Where each concern lives

| Concern                                                       | Where                                                                    |
| ------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Byte layout, per-message/field/enum semantics                 | [proto/agent.proto](proto/agent.proto) (as proto comments)               |
| WS framing, 64 KiB cap, lifecycle, close codes, versioning    | [docs/transport.md](docs/transport.md)                                   |
| Streaming layer, compression negotiation, inline policy, drag lifecycle | [docs/transfer.md](docs/transfer.md)                           |
| mDNS service definition, browse pattern, caching, scoping     | [docs/discovery.md](docs/discovery.md)                                   |
| Native-clipboard → wire MIME normalization (agent-side)       | [docs/mime.md](docs/mime.md)                                             |

Rule of thumb: a hard rule about one symbol (a field, message, enum value) lives on the proto. Anything cross-cutting (framing, discovery, MIME mapping tables, lifecycle diagrams) lives in `docs/`.

## What this protocol is *not*

- Not the input/video path. Keyboard/mouse and video are out-of-band of this spec; they ride the KVM's own channels.
- Not a service-discovery framework. mDNS is used pragmatically because it threads firewalls; the protocol doesn't depend on it (an agent that already knows the address can skip discovery entirely).
- Not transport-pluggable. The WS-over-TLS-over-CDC-NCM path is assumed; there's no negotiation for alternate carriers.
