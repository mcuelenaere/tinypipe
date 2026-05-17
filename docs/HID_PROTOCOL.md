# JetKVM Clipboard HID Protocol (v1)

Authoritative wire-protocol specification for the **JetKVM ↔ host-agent** USB HID channel that backs the JetKVM clipboard-sync feature.

Audience: authors of host-side agent software in any language. Implementations exist in any combination of `hidraw` (Linux), HIDAPI (cross-platform C), and IOKit (macOS). Bytes on the wire are normative; this document is the contract.

For the **other side** of the JetKVM bridge — the protocol JetKVM speaks to its browser-side web UI — see [`WEBRTC_PROTOCOL.md`](WEBRTC_PROTOCOL.md).

---

## 1. Overview & scope

The clipboard channel is a vendor-specific USB HID interface exposed by the JetKVM gadget. A small *host agent* opens the matching hidraw device, performs an authenticated handshake, and from then on exchanges clipboard events with the JetKVM in both directions. The JetKVM bridges those events to the operator's browser via a separate WebRTC data channel.

**In scope for v1:**

- Bidirectional plain UTF-8 text clipboard (`text/plain;charset=utf-8`).
- Multi-format message structure (so v2 can add HTML/RTF/PNG without breaking v1 receivers).
- Confidentiality + integrity against a hostile local userland process that can also open `/dev/hidrawN`.
- Liveness detection so the browser UI can fall back to the existing paste-as-keystrokes path when the agent is absent.

**Out of scope for v1** (deferred, may land in later protocol versions):

- Rendering of `text/html`, `text/rtf`, `image/*` (the wire carries them, but v1 consumers ignore everything except `mime_id = 0x01`).
- File-list / file-path clipboards.
- Pairing UX, multi-agent identity, token expiry policy.
- Lazy "advertise then request" fetching for large multi-format payloads.

---

## 2. Transport

### USB HID interface

The JetKVM gadget exposes a HID function with the following descriptor:

- HID **Usage Page**: `0xFF54` (vendor-defined)
- HID **Application Usage**: `0x4B56` (ASCII `"KV"`)
- Two reports, each 64 bytes:
  - **Report ID 1** — Input (device→host)
  - **Report ID 2** — Output (host→device)
- Interface descriptor: HID class, vendor subclass/protocol (`bInterfaceSubClass = 0`, `bInterfaceProtocol = 0`).
- One Interrupt-IN endpoint and one Interrupt-OUT endpoint, 64-byte max packet size.

The kernel-side character device on the JetKVM is `/dev/hidg3` (allocated by Linux's `hid` gadget driver in bind order alongside `hidg0..2` for keyboard, abs mouse, rel mouse).

### Agent device enumeration

The JetKVM gadget's USB Vendor ID, Product ID, iManufacturer, iProduct, and iSerialNumber are **user-mutable** via the web UI. Agents MUST NOT enumerate by VID/PID. The stable signature is the HID descriptor we ship.

An agent identifies the JetKVM clipboard interface as the HID interface that satisfies **all** of:

1. Top-level **Usage Page = `0xFF54`**.
2. Top-level **Usage = `0x4B56`**.
3. After opening, the first `HELLO` frame received from the JetKVM begins with the ASCII bytes `"JKVM"` (`0x4A 0x4B 0x56 0x4D`).

Conditions 1 and 2 are checked via the HID descriptor (`HIDIOCGRDESC` on Linux, `IOHIDDeviceGetProperty` on macOS, `HidD_GetPreparsedData` on Windows). Condition 3 is a runtime sanity check.

### Reading and writing

- An agent SHOULD open the device with `O_RDWR`.
- Each report is exactly 64 bytes on the wire. On Linux hidraw, the first byte written / read is the **Report ID**; on HIDAPI / IOKit, the API takes the Report ID as a separate argument and the payload is 64 bytes.
- Direction: agent **writes** reports with Report ID `0x02` (output to device); agent **reads** reports with Report ID `0x01` (input from device).

### Roles

- The **JetKVM** is the *server*: it idles in the `UNAUTH` state with `/dev/hidg3` open, ready to receive a connection. It does not retry, time out spontaneously, or push unsolicited frames.
- The **agent** is the *client*: it opens hidraw, initiates the handshake, performs reconnection, and drives any retry policy.

---

## 3. Frame format

The HID transport carries 64-byte interrupt reports. Each report is exactly one **frame**:

```
offset  size   field
0       1      opcode_flags
1       1      payload_len
2       62     payload
```

`opcode_flags` is a packed byte:

- bits 7..3 — **opcode** (5 bits, values `0x00..0x1F`)
- bit 2 — reserved (must be `0`)
- bit 1 — `flags.ack_req` (reserved for future use; v1 senders set `0`, v1 receivers ignore)
- bit 0 — `flags.last_fragment` — set on the final fragment of a logical message

To pack: `byte = (opcode << 3) | (ack_req << 1) | last_fragment`.
To unpack: `opcode = byte >> 3`, `last_fragment = byte & 1`, `ack_req = (byte >> 1) & 1`.

`payload_len` is the number of meaningful payload bytes (0..62). Bytes after `payload_len` up to offset 63 MAY be any value and MUST be ignored.

`payload` semantics depend on the opcode and the connection state. See §4 for the opcode table, §6 for the handshake payloads, §8 for AEAD-encrypted payloads, §9 for the message layer.

All multi-byte integers in this protocol are **little-endian** unless explicitly noted.

---

## 4. Opcodes

```
0x00   reserved              (a frame of all zeros MUST NOT parse as valid)
0x01   HELLO                 (handshake; both directions)
0x02   AUTH                  (agent → JetKVM only)
0x03   ACK                   (both directions; handshake success in UNAUTH,
                              message acknowledgement in AUTH)
0x04   NACK                  (both directions; handshake failure in UNAUTH,
                              message rejection in AUTH — payload = u8 reason)
0x05   PING                  (both directions, any state, cleartext, empty payload)
0x06   PONG                  (both directions, any state, cleartext, empty payload)
0x10   CLIPBOARD_WRITE       (both directions in AUTH state only; AEAD-encrypted)
0x1F   reserved              (escape opcode for future protocol-space extension)

0x07..0x0F   reserved
0x11..0x1E   reserved
```

Receivers MUST ignore frames with reserved opcodes (log + drop). Receivers MUST treat an unrecognised opcode in `AUTH` state the same way as a tag-verification failure (see §8).

### NACK reason codes

A `NACK` frame's payload is a single `u8` reason byte:

| Value | Name              | Valid in state | Meaning                                                  |
|-------|-------------------|----------------|----------------------------------------------------------|
| `1`   | `bad-hmac`        | UNAUTH         | Handshake HMAC verification failed                       |
| `2`   | `timeout`         | UNAUTH         | Handshake `AUTH` was not received within 60 s of HELLO   |
| `3`   | `protocol`        | any            | Malformed frame, wrong state, unknown opcode, version mismatch |
| `4`   | `token-rotated`   | AUTH           | Server-side regenerated the token; agent must re-handshake |
| `5`   | `decrypt-failed`  | AUTH           | AEAD `Open` returned an error                            |
| `6`   | `message-too-large` | AUTH         | Exceeded the 256 KiB per-message or 64 KiB per-representation cap |
| `7`   | `bad-mime`        | AUTH           | Message contained `mime_id = 0x00` or an oversized literal |

---

## 5. State machine

Each side maintains the same conceptual state machine. JetKVM and agent track it independently.

```
States: UNAUTH, AUTH
Initial state: UNAUTH

Per-direction counters maintained in AUTH state:
    message_seq_d2h    device→host message counter (u64, starts at 1)
    message_seq_h2d    host→device message counter (u64, starts at 1)
Per-direction session keys derived at handshake completion:
    k_d2h, k_h2d       32 bytes each
```

The JetKVM-side state machine is reactive only — it has no proactive timers other than the 60 s `AUTH`-timeout armed when a HELLO is sent and the 15 s liveness deadline maintained while in AUTH. Reconnection is driven by the agent.

```
state := UNAUTH

on service start:
    open /dev/hidg3
    state := UNAUTH
    (no traffic emitted)

on inbound HELLO (any state):
    drop session keys (if any)
    state := UNAUTH
    generate fresh 16-byte nonce
    send HELLO with that nonce
    arm 60 s AUTH-timeout

on inbound AUTH while UNAUTH:
    verify HMAC-SHA256(token, "auth" || nonce) against payload
    if ok:
        derive k_d2h, k_h2d (see §7)
        message_seq_d2h := message_seq_h2d := 1
        send ACK (empty)
        state := AUTH
        cancel AUTH-timeout
        start liveness deadline (15 s from now)
    else:
        send NACK(bad-hmac)
        drop nonce
        state := UNAUTH

on AUTH-timeout while UNAUTH:
    send NACK(timeout)
    drop nonce
    state := UNAUTH

on inbound AUTH while AUTH:
    drop frame (protocol violation, optional NACK(protocol))

on inbound PING (any state):
    send PONG
    reset liveness deadline

on inbound PONG (any state):
    reset liveness deadline

on inbound CLIPBOARD_WRITE / ACK / NACK while UNAUTH:
    drop frame, log (an attacker writing junk reports)

on inbound encrypted frame while AUTH:
    accumulate fragments by direction;
    when flags.last_fragment is set, call AEAD-Open (see §8);
    on success, deliver payload to message layer (§9);
    on failure (tag mismatch, decode error, size overflow):
        send encrypted NACK(decrypt-failed) (or NACK(bad-mime), etc.)
        increment failure counter;
        if 3 consecutive failures:
            state := UNAUTH
            drop session keys

on liveness deadline expiry (while AUTH):
    state := UNAUTH
    drop session keys

on server-side token regeneration event:
    if state = AUTH:
        send encrypted NACK(token-rotated)
        state := UNAUTH
        drop session keys

on USB rebind (external event):
    close /dev/hidg3
    reopen /dev/hidg3
    state := UNAUTH
    drop session keys
```

The implementation MUST emit liveness PINGs at a 5 s cadence whenever in AUTH state, regardless of which side last sent a frame.

---

## 6. Handshake

The agent initiates. JetKVM responds. Token onboarding (if the agent does not yet have a token) is the agent's responsibility — it happens between steps 2 and 3 below, and is opaque to JetKVM.

### Wire sequence

```
1. agent  → JetKVM   HELLO    payload = "JKVM" magic (4 bytes)
                                       || u16 agent_version (LE)
                              flags.last_fragment = 1

2. JetKVM → agent    HELLO    payload = "JKVM" magic (4 bytes)
                                       || u16 protocol_version = 1 (LE)
                                       || 16 random nonce bytes
                              flags.last_fragment = 1
                              JetKVM arms 60 s AUTH-timeout.

3. agent  → JetKVM   AUTH     payload = HMAC-SHA256(token, "auth" || nonce)
                                        (32 bytes)
                              flags.last_fragment = 1
                              The agent computes HMAC over the ASCII bytes
                              "auth" (4 bytes, no NUL) concatenated with the
                              16-byte nonce from step 2.

4. JetKVM → agent    ACK      empty payload — handshake succeeded
                              JetKVM transitions to AUTH; both
                              message_seq counters set to 1.
                  OR
                     NACK     u8 reason byte; channel returns to UNAUTH.
```

The `"JKVM"` magic in step 1 is a sanity-check: JetKVM SHOULD drop the connection (no reply at all) if the agent's HELLO does not start with that magic, since it strongly suggests an unrelated process opened the hidraw device. Likewise the agent SHOULD verify the magic in step 2.

### Token

- 32 bytes of cryptographically-secure randomness, generated by JetKVM.
- Encoded for human-readable display as RFC 4648 base32 without padding (lowercase or uppercase, conversion is case-insensitive) → 52 characters.
- The agent MUST decode back to the 32 raw bytes before computing the HMAC.

### Onboarding (informative)

When the agent does not yet have a token (first run after install, or after a `bad-hmac` NACK invalidated the stored value), it pauses between steps 2 and 3, presents a "Paste JetKVM pairing token here" dialog with focus in a text field, and waits for input. The user then uses the JetKVM web UI's "Type token to host" button, which keystroke-types the 52 base32 characters into whatever has keyboard focus on the host — typically the agent's dialog. The agent reads the value, persists it, computes the HMAC, and sends AUTH.

The protocol does not constrain the onboarding UX. An agent could equally well read the token from a config file, a CLI flag, or an environment variable. JetKVM allows up to 60 s between sending HELLO and receiving AUTH (the AUTH-timeout in §5), which is enough for a human action.

### Authenticator construction

```
mac = HMAC-SHA256(token, "auth" || nonce)
```

- Key: the 32 raw token bytes (NOT the base32-encoded string).
- Message: the 4 ASCII bytes `0x61 0x75 0x74 0x68` ("auth") concatenated with the 16 nonce bytes from JetKVM's HELLO.
- Output: 32 bytes, transmitted as the AUTH frame payload (no truncation).

JetKVM verifies with a constant-time comparison (`crypto/subtle.ConstantTimeCompare`).

---

## 7. Session key derivation

After a successful handshake (step 4 = ACK), both sides derive two independent ChaCha20-Poly1305 keys via HKDF-SHA256 (RFC 5869).

```
prk    = HKDF-Extract(salt = nonce,        ikm = token)
k_d2h  = HKDF-Expand (prk,   info = "jetkvm-clipboard-v1 d2h",  L = 32)
k_h2d  = HKDF-Expand (prk,   info = "jetkvm-clipboard-v1 h2d",  L = 32)
```

- `nonce` is the 16-byte nonce from the JetKVM's HELLO (step 2).
- `token` is the 32 raw token bytes (NOT the base32 string).
- `info` strings are ASCII, exact (no trailing NUL).
- Two independent keys mean each direction has an independent `message_seq` counter without any chance of nonce collision under one key.

---

## 8. Per-message AEAD

After handshake completion, every `CLIPBOARD_WRITE`, `ACK`, and `NACK` frame in the `AUTH` state carries an encrypted payload. `PING` and `PONG` frames remain cleartext and unauthenticated (their worst-case spoof is a degraded liveness signal).

The AEAD operation is **per message**, not per frame. The 16-byte Poly1305 tag is amortised across the whole logical message; individual HID frames carry only slices of the resulting ciphertext-plus-tag stream.

### Algorithm

ChaCha20-Poly1305 as specified in RFC 8439, used via the high-level AEAD API (`Seal` / `Open`).

### Nonce

12 bytes, constructed by:

```
nonce[0..7]   = LE64(message_seq)
nonce[8..11]  = 0x00 0x00 0x00 0x00
```

`message_seq` is taken from `message_seq_d2h` for device→host messages and `message_seq_h2d` for host→device messages. Each side maintains its own outbound counter and increments it by 1 after sealing each message; the inbound counter is implicit and tracked in lockstep.

Counters start at 1 immediately after the handshake completes. They reset on every fresh handshake. Counter wrap (2⁶⁴) is not a concern for v1; a long-lived session must re-handshake long before reaching it (any USB rebind or liveness timeout forces a reset).

### Associated Data (AAD)

The AAD is exactly **one byte**: the high 5 bits of the first frame's `opcode_flags`, with the low 3 bits cleared:

```
aad = opcode_flags & 0xF8       # the opcode bits, flags zeroed
```

This binds the ciphertext to the opcode (so an attacker cannot replay a captured `CLIPBOARD_WRITE` as if it were an `ACK` or vice versa) while leaving the per-frame `last_fragment` and reserved flag bits free to vary between fragments without invalidating the tag.

### Sender

To send an encrypted message:

1. Choose the opcode (`CLIPBOARD_WRITE`, `ACK`, or `NACK`) and build the cleartext payload P (the message-layer encoding for CLIPBOARD_WRITE, empty for ACK, or a single u8 for NACK).
2. Increment the per-direction outbound `message_seq` (or use it then increment — either works as long as both sides agree on which counter value is used in the nonce).
3. Compute `nonce` per the formula above.
4. Compute `ciphertext_and_tag = ChaCha20Poly1305-Seal(key, nonce, plaintext = P, aad = opcode & 0xF8)`. Output is `|P| + 16` bytes.
5. Fragment `ciphertext_and_tag` into chunks of at most 62 bytes.
6. For each chunk in order, emit a frame with:
   - `opcode_flags` = `opcode << 3` for non-final chunks, or `(opcode << 3) | 0x01` for the final chunk.
   - `payload_len` = chunk size in bytes.
   - `payload[0..payload_len]` = chunk bytes.

An empty message (e.g., a post-handshake ACK) still has `|P| = 0`, so `ciphertext_and_tag` is 16 bytes — one frame carries it with `payload_len = 16`.

### Receiver

To receive an encrypted message:

1. Read frames; for each frame whose opcode is `CLIPBOARD_WRITE` / `ACK` / `NACK`:
   - Verify the opcode matches the in-flight message's opcode (a multi-frame message MUST use the same opcode across all its fragments). If it differs from the first fragment's opcode, treat as a protocol error.
   - Append `payload[0..payload_len]` to a per-direction reassembly buffer.
   - Enforce the reassembly buffer size cap: 256 KiB + 16 bytes (the message cap plus the AEAD tag).
2. When a frame arrives with `flags.last_fragment = 1`:
   - Take the buffer's last 16 bytes as the tag; the rest is ciphertext.
   - Compute `nonce` from the receive-direction counter.
   - Call `plaintext = ChaCha20Poly1305-Open(key, nonce, buffer, aad = opcode & 0xF8)`.
   - On success: increment the receive-direction counter, deliver plaintext to the message layer, clear the reassembly buffer.
   - On failure: send `NACK(decrypt-failed)`; increment a consecutive-failure counter; if it reaches 3, close the session (state → UNAUTH, drop keys, emit absent).

### Replay protection

Per-direction `message_seq` is monotonic. Receivers MUST treat any attempt to replay an earlier message (where the implicit nonce would differ from the current counter value) as a tag-verification failure — the resulting ciphertext-with-AAD-and-nonce combination will not validate.

---

## 9. Message layer (`CLIPBOARD_WRITE` payload)

After AEAD decryption, the plaintext of a `CLIPBOARD_WRITE` frame is a multi-format clipboard item:

```
u8    n_formats        number of representations, ≥ 1

repeated n_formats times:
  u8    mime_id        see registry below
  if mime_id == 0xFF:
    u8    mime_len     0..254
    bytes mime_len     UTF-8 MIME type literal
  u8    encoding       0 = identity, 1 = deflate, 2 = lz4
  u32   data_len       LE; length of the encoded bytes that follow
  bytes data_len       representation data, optionally encoded per `encoding`
```

`mime_id = 0x00` is invalid; on receipt → `NACK(bad-mime)`. The literal-follows escape (`0xFF`) MUST be honored so future MIME types can reach v1+ receivers (which will simply log and skip them).

### MIME identifier registry

The registry is frozen at protocol version 1. Future versions may extend the table.

| ID     | MIME                                  | Notes                              |
|--------|---------------------------------------|------------------------------------|
| `0x01` | `text/plain;charset=utf-8`            | **v1 workhorse — only format v1 senders MUST emit and v1 receivers MUST render** |
| `0x02` | `text/plain`                          | No charset                         |
| `0x03` | `text/html`                           | Rich text from browsers/Word       |
| `0x04` | `text/rtf`                            | Word/Outlook copy                  |
| `0x05` | `application/rtf`                     | Alternate RTF MIME                 |
| `0x06` | `image/png`                           |                                    |
| `0x07` | `image/jpeg`                          |                                    |
| `0x08` | `image/gif`                           |                                    |
| `0x09` | `image/bmp`                           | Win32 native screenshot format     |
| `0x0A` | `image/tiff`                          |                                    |
| `0x0B` | `image/webp`                          |                                    |
| `0x0C` | `application/x-jetkvm-files`          | Reserved for future file-list payload |
| `0x0D` | `text/uri-list`                       | URL drag/drop                      |
| `0x80` | `application/octet-stream`            | Last-resort                        |
| `0xFF` | (escape) literal MIME string follows  |                                    |

Other IDs are reserved.

A receiver that does not recognise a `mime_id` MUST skip the entry (consuming its `encoding`, `data_len`, and `data_len` bytes) and continue parsing.

---

## 10. Compression

Compression is per-representation. The `encoding` byte applies only to the bytes of one (`mime_id`, ..., `data`) tuple.

| Value  | Codec                                         |
|--------|-----------------------------------------------|
| `0x00` | identity                                      |
| `0x01` | raw DEFLATE (RFC 1951; **no gzip or zlib header**) |
| `0x02` | LZ4 frame format (the framed `lz4` format with magic `0x184D2204`, RFC-ish but de-facto-standard — pierrec/lz4 calls this "frame" as opposed to "block") |

Receivers MUST reject `encoding > 2` with `NACK(protocol)`.

Decoded length cap: 1 MiB per representation. On overflow during decode → `NACK(message-too-large)`.

### Sender policy

The sender SHOULD apply a size-aware policy to choose the codec:

- For `text/*` representations ≥ 256 bytes uncompressed, encode with deflate; if deflate happens to grow the data, fall back to identity.
- For already-compressed types (`image/png`, `image/jpeg`, `image/webp`, anything pre-compressed), use identity.
- LZ4 is implemented end-to-end (v1 receivers MUST decode it) but the v1 sender does not preferentially emit it; it is provided so a v2 agent emitting binary data can pick it without a protocol bump.

---

## 11. Size limits

| Subject                              | Limit     | Behaviour on overflow                 |
|--------------------------------------|-----------|---------------------------------------|
| Single representation (after decode) | 64 KiB    | `NACK(message-too-large)`             |
| Total reassembled CLIPBOARD_WRITE plaintext | 256 KiB | `NACK(message-too-large)`        |
| MIME literal (`mime_id = 0xFF`)      | 254 bytes | `NACK(bad-mime)`                      |
| In-flight messages per direction     | 1         | A receiver SHOULD treat a new fragment with a different opcode while a message is in progress as `NACK(protocol)`. |

Senders MUST NOT split a single message across messages of different opcodes; one CLIPBOARD_WRITE is one logical message regardless of fragment count.

---

## 12. Liveness

While in `AUTH` state, both sides send a `PING` frame every **5 seconds** of outbound silence (i.e., reset a 5 s timer on every outbound frame; when it expires, send PING). Receivers respond to every PING with a PONG.

A side that receives **no inbound traffic for 15 seconds** considers the peer absent: transition to `UNAUTH`, drop session keys. On the JetKVM side this also emits the `clipboardAgentStateChanged({state:"absent"})` JSON-RPC notification described in `WEBRTC_PROTOCOL.md`.

Recovery is agent-driven (§5).

---

## 13. Rebind recovery

The JetKVM USB gadget is reconfigured when the user toggles any USB function on or off. Reconfiguration unbinds and re-binds the UDC, which makes `/dev/hidg3` briefly unavailable and invalidates any host-side hidraw file descriptor.

Agent behaviour on rebind:

1. The hidraw read/write fails with an error (`ENXIO`, `ENODEV`, or similar).
2. Close the fd; wait up to a few seconds for the device to reappear (`/dev/hidraw*` for the same VID/PID, distinguished by the Usage Page check).
3. Re-open and restart from HELLO (§6, step 1).
4. The stored token (if any) is re-used; no re-prompt unless authentication fails.

JetKVM-side behaviour on rebind is described in §5.

---

## 14. Reference test vectors

These vectors are generated by the reference Go implementation in
`internal/clipboard/protocol_test.go::TestReferenceVectors`. Anyone implementing
this protocol against another language should reproduce them byte-for-byte.

All values are hex; whitespace is purely for readability.

### Vector A — handshake material

Fixed inputs:

```
token (32 bytes, hex):
    00 01 02 03 04 05 06 07  08 09 0A 0B 0C 0D 0E 0F
    10 11 12 13 14 15 16 17  18 19 1A 1B 1C 1D 1E 1F

nonce (16 bytes, hex, sent by JetKVM in HELLO):
    A0 A1 A2 A3 A4 A4 A6 A7  A8 A9 AA AB AC AD AE AF
```

Derived values:

```
HMAC-SHA256(token, "auth" || nonce) =
    A7 84 88 4D 56 C2 F2 27  1E 36 E6 17 F3 C1 7B E8
    FD CF 85 B1 1D DE B0 96  4B 9E 23 BC 12 54 D0 A8

The 32-byte HMAC bytes above are what the agent transmits in the AUTH
frame payload.

Session keys (32 bytes each) are derived as:
    prk    = HKDF-Extract(salt = nonce, ikm = token)   (using SHA-256)
    k_d2h  = HKDF-Expand(prk, "jetkvm-clipboard-v1 d2h", 32)
    k_h2d  = HKDF-Expand(prk, "jetkvm-clipboard-v1 h2d", 32)

To verify k_d2h / k_h2d are correct, an implementation can re-seal Vector B
and Vector C below and compare with the listed ciphertext_and_tag bytes.
```

### Vector B — empty ACK (AEAD smoke test, d2h)

The post-handshake ACK that the JetKVM emits to acknowledge a successful AUTH.

```
key       = k_d2h from Vector A
nonce     = LE64(1) || 00 00 00 00              (i.e. message_seq = 1)
aad       = 0x18                                (opcode ACK = 0x03 → 0x03 << 3 = 0x18)
plaintext = (empty)

ciphertext_and_tag (16 bytes — pure Poly1305 tag) =
    3D 94 18 B2 F8 CD 80 85  EC A0 B9 DC 36 4B 2B D9

On the wire — single 64-byte frame:
  byte 0       = (0x03 << 3) | 0x01 = 0x19      (opcode=ACK, last_fragment=1)
  byte 1       = 0x10                           (payload_len = 16)
  bytes 2..17  = ciphertext_and_tag from above
  bytes 18..63 = any value (MUST be ignored by receivers)
```

### Vector C — short CLIPBOARD_WRITE of "hello world" (h2d)

A single-fragment CLIPBOARD_WRITE from the agent, carrying the UTF-8 text
"hello world" as `text/plain;charset=utf-8`, no compression.

```
key       = k_h2d from Vector A
nonce     = LE64(1) || 00 00 00 00              (i.e. message_seq = 1, fresh session)
aad       = 0x80                                (opcode CLIPBOARD_WRITE = 0x10 → 0x10 << 3 = 0x80)

plaintext (18 bytes) = message-layer encoding of one format:
    01                                          # n_formats = 1
    01                                          # mime_id = 0x01 (text/plain;charset=utf-8)
    00                                          # encoding = identity
    0B 00 00 00                                 # data_len = 11 (LE)
    68 65 6C 6C 6F 20 77 6F 72 6C 64            # "hello world"

ciphertext_and_tag (18 + 16 = 34 bytes) =
    CC 7F B3 24 A8 91 BC C8  DB 14 EE CA 67 E8 44 55
    02 75 DF 9E 8C 08 A2 66  C4 C8 D2 BD F7 0C 8B 14
    D9 D3

On the wire — single 64-byte frame (34 bytes ≤ 62 fits in one fragment):
  byte 0       = (0x10 << 3) | 0x01 = 0x81      (opcode=CLIPBOARD_WRITE, last_fragment=1)
  byte 1       = 0x22                           (payload_len = 34)
  bytes 2..35  = ciphertext_and_tag from above
  bytes 36..63 = any value (MUST be ignored)
```

### Vector D / E — deflate and LZ4 round-trips

The reference implementation also exercises deflate (encoding=1) and LZ4
(encoding=2) round-trips with bulk text, but the resulting ciphertext_and_tag
bytes depend on the codec library's implementation choices (compression
level, window size). For these the spec defers to the per-codec standards:

- **Deflate** is RFC 1951 raw — implementations producing different but
  equivalent compressed bitstreams are both valid as long as the receiver can
  decompress to the original bytes.
- **LZ4** is the lz4 frame format (magic `0x184D2204`) per [the lz4 frame
  spec](https://github.com/lz4/lz4/blob/release/doc/lz4_Frame_format.md).

Implementations should verify their codecs round-trip against the JetKVM
reference implementation in `protocol_test.go::TestEncodingDeflateRoundTrip` /
`TestEncodingLZ4RoundTrip`, but bit-exact ciphertext compatibility across
implementations is not required for the compressed representations.

---

## 15. Versioning

This document specifies **protocol version 1** (`u16 = 0x0001`).

A v1 JetKVM receiver MUST reject any HELLO whose `protocol_version` field is not `1` with `NACK(protocol)` and close the channel. A v1 agent MUST likewise reject a JetKVM HELLO whose `protocol_version` is not `1`.

Forward-compat hooks deliberately built into v1:

- 5-bit opcode space leaves 23 unassigned values for future opcodes.
- `flags.bit2` and `flags.bit1` are reserved.
- `0x1F` opcode is reserved as an escape for a future opcode-space extension.
- `0xFF` mime_id allows arbitrary new MIME types without a new registry entry.
- `0x03..0xFE` encoding values are reserved for future codecs (zstd, brotli, etc.).
- The 256 KiB / 64 KiB / 254-byte limits can be increased without a wire-format change if both peers advertise the same higher version.

---

*See [`WEBRTC_PROTOCOL.md`](WEBRTC_PROTOCOL.md) for the JetKVM ↔ web UI side of the bridge.*
