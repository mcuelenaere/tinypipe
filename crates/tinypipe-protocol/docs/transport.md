# Transport, lifecycle, and versioning

This document covers everything about the wire that isn't a per-message rule (those live in [`../proto/agent.proto`](../proto/agent.proto)): how frames are carried, how a connection evolves, which close codes the relay emits, and how the protocol is versioned.

## Framing

- **Each WebSocket binary frame** carries one serialized `Envelope` (proto3, package `tinypipe.v1`).
- The WebSocket itself lives between agent and KVM device (over TLS on CDC-NCM); a separate WebRTC data channel labelled `host_bridge` carries the same bytes between the device and the KVM client. The relay copies bytes verbatim between the two transports, so the protocol is end-to-end between agent and client.
- **Frame size cap: 64 KiB (65 536 bytes).** The relay forwards each WS frame as exactly one WebRTC `host_bridge` data-channel send, and browsers negotiate an SCTP `max-message-size` of 256 KiB (Chromium) at best — 64 KiB is the RFC 8841 universal default every conformant peer accepts. The relay closes the WS with code `1009 Message Too Big` on any oversize frame. Endpoints SHOULD self-enforce well below this cap; an offer with too much inline data is misbehaviour the relay can't gracefully report through the application layer.
- **Nothing large travels in one frame.** A representation too big to inline is pulled over the streaming layer instead, which slices it into frames that each fit the cap — so size is a matter of how many frames a transfer takes, never a failure. See [transfer.md](transfer.md) for the inline-vs-stream policy and the framing arithmetic.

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
either side announces content: ClipboardOffer, or DragOffer … DragEnd
        │
        ▼
the receiver pulls what didn't ride inline:
StreamOpen → StreamData … → StreamClose
        │
        ▼
either side closes the WS, OR the relay forces a close
```

The agent MUST NOT send `Hello` on WS-open and MUST reply to every inbound `Hello` from the client — see the comment on `Hello` in [`agent.proto`](../proto/agent.proto) for why.

## Close codes

Standard WebSocket close codes:

| Code   | Meaning                                                                |
| ------ | ---------------------------------------------------------------------- |
| `1002` | Protocol error — receiver rejected an `Envelope` whose `version` ≠ `1` |
| `1009` | Message Too Big — relay observed a frame > 64 KiB                      |
| `1011` | Going away — agent superseded by another agent on the same device     |

Application-defined close codes the relay may emit:

| Code   | Meaning                                                                    |
| ------ | -------------------------------------------------------------------------- |
| `4001` | Token rotated server-side; agent must fetch the new token and re-handshake |
| `4002` | `clipboard_sync` toggle turned off                                         |

## Versioning

- **Wire version.** `Envelope.version` is `1` in v1. A breaking change to the framing or transport (extremely unlikely) bumps this to `2`. v1 endpoints reject `version != 1` with WS close `1002`.
- **Per-feature version.** Each enum value in `Feature` is a specific version of a specific feature (`FEATURE_CLIPBOARD_V1`, `FEATURE_DRAG_V1`). v2 of an existing feature would be a *new* enum value (`FEATURE_CLIPBOARD_V2`) alongside `_V1`, never a reuse. Both sides advertise every version they support; senders pick the highest mutual version. Receivers that don't see a feature in the peer's hello MUST NOT send messages gated by it.
- **Additive proto changes.** Adding fields to existing messages uses new proto field numbers per standard proto3 versioning. Both ends silently skip unknown fields.
- **Enum extension.** New `Compression` or `Status` enum values are forward-compatible — proto3 preserves unknown numerics, and the negotiation pattern (`Hello.compressions`) prevents senders from using values the receiver wouldn't understand.
