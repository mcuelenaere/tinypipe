# Transport, lifecycle, and versioning

This document covers everything about the wire that isn't a per-message rule (those live in [`../proto/agent.proto`](../proto/agent.proto)): how frames are carried, who authenticates whom, how a connection evolves, which close codes the relay emits, and how the protocol is versioned.

## Framing

- **Each WebSocket binary frame** carries one serialized `Envelope` (proto3, package `tinypipe.v1`).
- The WebSocket itself lives between agent and KVM device (over TLS on CDC-NCM); a separate WebRTC data channel labelled `host_bridge` carries the same bytes between the device and the KVM client. The relay copies bytes verbatim between the two transports, so the protocol is end-to-end between agent and client. Each agent WS has its own channel — see [Multiple agents](#multiple-agents).
- **Frame size cap: 64 KiB (65 536 bytes).** The relay forwards each WS frame as exactly one WebRTC `host_bridge` data-channel send, and browsers negotiate an SCTP `max-message-size` of 256 KiB (Chromium) at best — 64 KiB is the RFC 8841 universal default every conformant peer accepts. The relay closes the WS with code `1009 Message Too Big` on any oversize frame. Endpoints SHOULD self-enforce well below this cap; an offer with too much inline data is misbehaviour the relay can't gracefully report through the application layer.
- **Nothing large travels in one frame.** A representation too big to inline is pulled over the streaming layer instead, which slices it into frames that each fit the cap — so size is a matter of how many frames a transfer takes, never a failure. See [transfer.md](transfer.md) for the inline-vs-stream policy and the framing arithmetic.

## Authentication

The relay authenticates nobody. It accepts every `GET /agent` WebSocket upgrade while its clipboard-sync toggle is on, and answers `403` while it's off. It listens only on its USB link-local address, so only the machine on the other end of the cable can reach it.

Trust is decided at the endpoints, once per peer:

- **The agent's user allows the device.** The first time a `device_id` shows up, the agent asks its local user, showing the id, the MAC encoded in the device's link-local address, and the interface it arrived on. Nothing is sent to a device the user hasn't allowed.
- **The agent pins the relay.** On the first connection after the user allows a device, the agent records a SHA-256 of the relay's TLS certificate. It then refuses any relay that presents a different certificate or can't prove it holds that certificate's key, and asks its user again. The relay SHOULD keep its TLS certificate across restarts: agents pin the whole certificate, so a new one looks like a new device.
- **The client's operator allows the agent.** The agent answers every `ClientHello` with an `AgentHello` that signs the client's fresh nonce with its per-device Ed25519 key. The client verifies it, recognises allowed keys, and asks the operator about new ones. The exact rules are on `ClientHello` / `AgentHello` in [`agent.proto`](../proto/agent.proto).

## Multiple agents

Several agents may be connected at once, for example a second app on the target knocking while tinypipe is already syncing. The relay never displaces one agent for another:

- **One bridge per agent.** For every agent WS, the relay opens its own ordered, reliable `host_bridge` data channel on the client's peer connection. When a client session starts, the relay opens channels for all agents already connected.
- **Closed together.** When an agent's WS closes, the relay closes its channel. When the client closes a channel (its operator denied or removed that agent), the relay closes that agent's WS with code `4003`.

Each bridge is an independent session: its own hello handshake, offers and streams.

## Connection lifecycle

```
the agent's user allows the device (once)
        │
        ▼
WS upgrade succeeds; the agent checks the relay's certificate pin
        │
        ▼
WS sits idle (modulo pings) until a client engages;
the relay opens a host_bridge channel for this agent
        │
        ▼
client ships ClientHello(nonce) → agent replies with AgentHello(key, signature)
        │
        ▼
client verifies; an unknown key waits for the operator
(denied → the client closes the channel → the relay closes the WS with 4003)
        │
        ▼
either side announces content: ClipboardOffer, or DragOffer … DragEnd
        │
        ▼
the receiver pulls what didn't ride inline:
StreamOpen → StreamData … → StreamClose
        │
        ▼
either side closes the WS, OR the relay forces a close
```

The agent MUST NOT send `AgentHello` on WS-open and MUST reply to every inbound `ClientHello` — see the comment above `Capabilities` in [`agent.proto`](../proto/agent.proto) for why.

## Close codes

Standard WebSocket close codes:

| Code   | Meaning                                                                |
| ------ | ---------------------------------------------------------------------- |
| `1002` | Protocol error — receiver rejected an `Envelope` whose `version` ≠ `1` |
| `1009` | Message Too Big — relay observed a frame > 64 KiB                      |

Application-defined close codes the relay may emit:

| Code   | Meaning                                                                                        |
| ------ | ---------------------------------------------------------------------------------------------- |
| `4002` | `clipboard_sync` toggle turned off                                                             |
| `4003` | A client closed this agent's bridge: its operator denied or removed the agent. Retry slowly. |

## Versioning

- **Wire version.** `Envelope.version` is `1` in v1. A breaking change to the framing or transport (extremely unlikely) bumps this to `2`. v1 endpoints reject `version != 1` with WS close `1002`.
- **Per-feature version.** Each enum value in `Feature` is a specific version of a specific feature (`FEATURE_CLIPBOARD_V1`, `FEATURE_DRAG_V1`). v2 of an existing feature would be a *new* enum value (`FEATURE_CLIPBOARD_V2`) alongside `_V1`, never a reuse. Both sides advertise every version they support; senders pick the highest mutual version. Receivers that don't see a feature in the peer's hello MUST NOT send messages gated by it.
- **Additive proto changes.** Adding fields to existing messages uses new proto field numbers per standard proto3 versioning. Both ends silently skip unknown fields.
- **Enum extension.** New `Compression` or `Status` enum values are forward-compatible — proto3 preserves unknown numerics, and the negotiation pattern (`Capabilities.supported_compressions`) prevents senders from using values the receiver wouldn't understand.
- **Unreleased.** Nothing speaking v1 has shipped, so v1 is still being reshaped in place (field renumbering included) without a version bump.
