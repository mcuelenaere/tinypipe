# Transfers: offers, the streaming layer, compression, and drag

This document covers everything about moving representation bytes that isn't a
single per-message rule (those live as comments on [`../proto/agent.proto`](../proto/agent.proto)):
the offer→stream shape both features share, how compression is negotiated, how
flow control works, and the drag-and-drop lifecycle.

Two features share one transport, each gated by a `Feature` bit in the hellos'
`Capabilities`:

- **`FEATURE_CLIPBOARD_V1`** — clipboard sync, announced with `ClipboardOffer`.
- **`FEATURE_DRAG_V1`** — drag-and-drop, announced with `DragOffer` and ended
  with `DragEnd`.

Both carry the same `Payload`, and both pull bytes over the same streaming
layer. A receiver MUST NOT send a message gated by a feature the peer's latest
hello did not advertise.

## Payload and representations

A `Payload` is a list of `Representation`s **of one object**. A representation
with `file_name` set **is a file**; without it, it's a content form
(`text/plain`, `text/html`, `image/png`, …). The receiver is **target-driven**:

- a content target (a text field, a document) picks the unnamed representation
  whose `mime` it understands;
- a file target (Finder, Explorer) takes **all** named representations.

So one drag of selected text can offer `text/plain` + `text/html` content forms
*and* a `note.txt` file; a text field uses a content form, the desktop takes the
file. Multiple files are multiple named representations.

### Inline vs stream

Each representation declares its `size` (uncompressed) and `compression`. Small
ones ride **inline** on the offer to save a round-trip; larger ones are
**streamed**. A sender inlines greedily while the offer envelope stays under the
64 KiB frame cap (a lone small representation may use most of the budget; many
representations each inline only until the offer fills). `inline` present (even
empty) ⇒ apply directly; absent ⇒ open a stream. Files normally stream, but a
tiny file may inline too.

## The streaming layer

```
receiver → StreamOpen{ stream_id, source = ClipboardItem|DragItem{ id, index } }
sender   → StreamData{ stream_id, data }   (repeated, ordered)
sender   → StreamClose{ stream_id, status = COMPLETE | … }
```

- **Forward-only, server-streaming** (think gRPC server-streaming over the
  opaque relay). The receiver opens one stream; the sender pushes ordered
  `StreamData` frames, then exactly one `StreamClose`. The WS and the
  `host_bridge` data channel are reliable + ordered, so the receiver simply
  appends. There are **no offsets, no random access, and no resume** in v1.
- **Compress once, then frame.** The sender compresses the whole representation
  as a single stream (per its `compression`) and slices the compressed output
  into frames that each fill ~64 KiB minus protobuf overhead. `StreamData`
  carries no per-frame codec — the algorithm is fixed for the stream by the
  representation's `compression`.
- **Termination.** `StreamClose{COMPLETE}` is success (the receiver verifies the
  decompressed length equals the representation's `size`). The sender may close
  early with `NOT_FOUND` / `IO_ERROR` / `UNAVAILABLE` / `ERROR`. A receiver
  aborts with `StreamCancel{stream_id}`; the sender confirms with
  `StreamClose{CANCELLED}`.
- **Two id spaces.** The **receiver** of an offer allocates `stream_id`s when it
  opens streams; the **sender** reuses the opener's id on its `StreamData`/
  `StreamClose`. Because `StreamData` only ever flows sender→receiver, a frame a
  side *receives* always belongs to a stream it *opened*, and a frame it *sends*
  always belongs to a stream the peer opened — so the two id spaces never
  collide even when both sides stream concurrently.

## Compression negotiation

The algorithms are `NONE`, `DEFLATE` (raw RFC 1951), `ZSTD` (RFC 8878), and
`BROTLI` (RFC 7932). `Capabilities.supported_compressions` lists the algorithms a side
can **decode**; a sender then picks the best **mutually-supported** one per
representation, skipping compression for already-compressed content (e.g.
`image/png`). Every endpoint MUST support `NONE` and SHOULD support `DEFLATE`;
`ZSTD` and `BROTLI` are used only when the peer advertises them. A receiver MUST
treat an unknown numeric `Compression` value as a decode failure for that
stream. New algorithms get new enum values. The two optional codecs cover the
two ends of the trade-off: `ZSTD` favours speed (it also spans the range via its
level and stores incompressible blocks uncompressed, so no separate "fast" codec
is needed), while `BROTLI` favours ratio and is preferred for text-like content.

## Flow control

There is **no application-level credit scheme** — flow control is **transport
backpressure**. The sender's WS write blocks when its send buffer fills, which
happens once the relay stops draining the agent WS.

> **Relay requirement.** The relay MUST stop reading the agent WS when the
> `host_bridge` data channel's `bufferedAmount` is high (and resume when it
> drains), so a fast sender can't buffer unboundedly inside the relay. This is
> the symmetric pacing the client→agent upload path already does.

## Receiving files

`file_name` and `size` are **peer-supplied and untrusted**. Every endpoint that
writes a received representation to disk MUST enforce the following — a
conforming sender never trips these, so rejecting is always safe:

- **Name** — treat `file_name` as exactly one path component and **reject**
  (don't rewrite) anything else: a path separator of either flavour, `..` or
  `.`, a colon (Windows drive-relative paths and NTFS alternate data streams),
  control characters, a trailing dot or space (Windows silently strips them), an
  over-long name, or a Windows reserved device name (`CON`, `NUL`, `COM1`…).
  Check these on every platform, not just Windows: a received tree may be read
  from one later.
- **Placement** — write to a temp file *in the destination directory* and move
  it into place only once the transfer completes and its length matches `size`.
  A reader must never observe a partial file under the real name, and the move
  must be a rename on the same filesystem, not a copy.
- **Overwrite** — never clobber an existing file. Claim the final name
  atomically (`O_EXCL` / `CREATE_NEW`) and disambiguate collisions with a
  suffix; two concurrent transfers of the same name must both land.
- **Size** — preflight `size` against free space (keeping some headroom) and
  against an absolute per-file ceiling *before* accepting, then enforce that
  ceiling **incrementally** while writing, so a sender that streams more than it
  declared fails on the offending write rather than after filling the volume. A
  transfer whose final length ≠ `size` is discarded, not published.
- **Cleanup** — remove the partial file on any failure, on `StreamCancel`, on a
  non-`COMPLETE` `StreamClose`, on `DragEnd{CANCELLED}`, on a superseding
  offer, and on disconnect. Sweep temp files a crash left behind.

A receiver that cannot satisfy a transfer (unsafe name, no space) SHOULD send
`StreamCancel` rather than let the sender stream a whole file into the void.

## Clipboard supersede

`ClipboardOffer.clipboard_id` is monotonic per sender. A new offer **supersedes**
the sender's previous one: the receiver drops pending pulls and stale frames for
the old `clipboard_id` (the user copied something new). `DragOffer`s are
**concurrent** (not superseding) and are torn down by `DragEnd`.

## Drag lifecycle

A drag has an **origin** (the side the operator picked it up on — it holds the
`Payload` and sends `DragOffer`) and a **proxy** (the other side, which engages
its *local* OS drag machinery so the gesture looks native there). Bytes do
**not** flow during the move — only on drop, lazily.

`DragEnd` is sent by the **client** (where the operator physically releases):

- `DRAG_STATUS_DROPPED` — the operator completed the drop. The proxy finalizes
  its OS drop; a target app reading the files opens `StreamOpen` streams that
  pull the bytes. **Per-representation delivery success is each stream's
  `StreamClose{COMPLETE}`**, not `DragEnd`.
- `DRAG_STATUS_CANCELLED` — aborted (Esc, or released over no valid target). The
  proxy tears down its OS drag; no streams open.

The cursor itself rides the KVM's HID input channel, **out-of-band of this
protocol** — `DragEnd` only correlates the operator's release with the
host_bridge transfer.

## Hello reset

Receiving a hello (`ClientHello` or `AgentHello`) **resets all per-connection
state** — in-flight streams, outstanding offers, and the peer's negotiated
compressions/features — and re-adopts the peer's `capabilities`. The relay
never signals connect/disconnect, so on a bridge a fresh `ClientHello` means a
fresh peer (the client reconnected). `user_agent` is informational only.
