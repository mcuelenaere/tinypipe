# tinypipe-protocol

Proto3 schema and generated Rust bindings for the tinypipe host-agent ↔ client wire protocol. This crate is authoritative for the protocol — both the byte layout and the surrounding semantics.

The protocol is spoken between a **host-side agent** (`tinypipe`, running on the OS that's plugged into the KVM device) and a **KVM client** (the device's web UI, or a native client like Regi). The KVM device in the middle is a transparent byte relay — it authenticates the agent at the WebSocket upgrade boundary, then forwards every binary frame in both directions without parsing them. Both endpoints implement this spec; the relay does not. Any IP-KVM that implements the relay and the discovery advertisement works — no agent-side changes needed per device.

Two features ride the same transport, each gated by a `Feature` bit in the hello handshake: **clipboard sync** (`FEATURE_CLIPBOARD_V1`, `ClipboardOffer`) and **drag-and-drop** (`FEATURE_DRAG_V1`, `DragOffer`/`DragEnd`). Both announce a `Payload` (a list of representations of one object) and pull the bytes over a shared forward-only **streaming layer** (`StreamOpen` → `StreamData…` → `StreamClose`). See [docs/transfer.md](docs/transfer.md).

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

- The agent and the client are the endpoints. Everything in this spec is end-to-end between them, including who trusts whom: the agent's user allows the device, and the client's operator allows the agent, whose `AgentHello` proves its identity.
- The relay authenticates nobody. It gives each agent WS its own WebRTC data channel and copies bytes between the two; its one extra job is closing an agent's WS when a client closes that channel. See [docs/transport.md](docs/transport.md#authentication).

## End-to-end flow

1. **Discovery** — the KVM device announces `_tinypipe-relay._tcp.local` via unsolicited mDNS on its `usb0` link. The agent browses, resolves SRV+TXT+AAAA, and gets a `[fe80::…%usb0]:7782` address. See [docs/discovery.md](docs/discovery.md).
2. **Consent + WS upgrade** — the first time a device shows up, the agent asks its user whether to allow it. Once allowed, the agent opens `wss://[ip%iface]:7782/agent` and holds the relay to the TLS certificate it saw the first time. The relay starts forwarding.
3. **Hello handshake** — the WS sits idle until a client engages on the other side of the relay. The client ships a `ClientHello` (with a fresh nonce) first; the agent replies with an `AgentHello` that signs it. The client asks its operator about agents it doesn't know. See the comments on `ClientHello` / `AgentHello` in [proto/agent.proto](proto/agent.proto).
4. **Exchange** — either side announces content with a `ClipboardOffer` (clipboard sync) or `DragOffer` (drag-and-drop). Small representations ride inline on the offer; larger ones are pulled over the streaming layer (`StreamOpen` → `StreamData…` → `StreamClose`). Per-message semantics live on the proto; the streaming/compression/drag-lifecycle rules live in [docs/transfer.md](docs/transfer.md).
5. **Close** — either endpoint or the relay can close the WS. Close codes are listed in [docs/transport.md](docs/transport.md).

## Where each concern lives

| Concern                                                       | Where                                                                    |
| ------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Byte layout, per-message/field/enum semantics                 | [proto/agent.proto](proto/agent.proto) (as proto comments)               |
| WS framing, 64 KiB cap, auth, lifecycle, close codes, versioning | [docs/transport.md](docs/transport.md)                              |
| Streaming layer, compression negotiation, inline policy, drag lifecycle | [docs/transfer.md](docs/transfer.md)                           |
| mDNS service definition, browse pattern, caching, scoping     | [docs/discovery.md](docs/discovery.md)                                   |
| Native-clipboard → wire MIME normalization (agent-side)       | [docs/mime.md](docs/mime.md)                                             |

Rule of thumb: a hard rule about one symbol (a field, message, enum value) lives on the proto. Anything cross-cutting (framing, discovery, MIME mapping tables, lifecycle diagrams) lives in `docs/`.

## What this protocol is *not*

- Not the input/video path. Keyboard/mouse and video are out-of-band of this spec; they ride the KVM's own channels.
- Not a service-discovery framework. mDNS is used pragmatically because it threads firewalls; the protocol doesn't depend on it (an agent that already knows the address can skip discovery entirely).
- Not transport-pluggable. The WS-over-TLS-over-CDC-NCM path is assumed; there's no negotiation for alternate carriers.
