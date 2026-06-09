# MIME handling

**The wire carries real, canonical IANA MIME types verbatim** (`image/jpeg`, `text/rtf`, `application/pdf`, …). There is no protocol-level allow-list: each endpoint maps its native clipboard formats to canonical MIMEs on read and back on write, and a receiver simply drops representations it can't render. The only wire-level check is a shape sanity validator (`is_valid_mime` in `tinypipe-protocol`): `type/subtype` of RFC 2045 token characters, optional `;parameters`, ≤ 255 bytes.

## Agent-side native ↔ MIME mapping

The agent maps native format names through per-platform tables (`tinypipe-core`'s `format_map`); a native name that is already MIME-shaped (contains `/`) passes through normalized. Everything else — private UTIs (`dyn.*`), app-registered Windows formats, X11 pseudo-MIMEs like `x-special/gnome-copied-files` — is **dropped with a debug log**, never tunneled.

| Source               | Native identifier                          | Wire MIME                                              |
| -------------------- | ------------------------------------------ | ------------------------------------------------------ |
| macOS (NSPasteboard) | `public.utf8-plain-text`                   | `text/plain;charset=utf-8`                             |
|                      | `public.html`                              | `text/html`                                            |
|                      | `public.png` / `public.jpeg` / `public.tiff` / `com.compuserve.gif` / `public.svg-image` | `image/png` / `image/jpeg` / `image/tiff` / `image/gif` / `image/svg+xml` |
|                      | `public.rtf` / `com.adobe.pdf`             | `text/rtf` / `application/pdf`                         |
|                      | other non-MIME-shaped UTIs                 | drop                                                   |
| Windows              | `CF_UNICODETEXT`                           | `text/plain;charset=utf-8` (UTF-16 → UTF-8 transcode)  |
|                      | `HTML Format`                              | `text/html` (CF_HTML preamble stripped on read, re-added on write) |
|                      | `PNG` / `JFIF` / `GIF` / `TIFF`            | `image/png` / `image/jpeg` / `image/gif` / `image/tiff` |
|                      | `Rich Text Format` / `PDF`                 | `text/rtf` / `application/pdf`                         |
|                      | `CF_DIB` / `CF_DIBV5` / `CF_BITMAP`        | drop — the standard bitmap formats aren't reachable as registered named formats; re-encoding via `get_image` is a possible follow-up |
| Linux X11            | `UTF8_STRING` / `text/plain[;charset=…]` atoms | `text/plain;charset=utf-8`                         |
|                      | other MIME-shaped atoms                    | verbatim, normalized                                   |
|                      | `STRING` / `TEXT` / `COMPOUND_TEXT`        | drop (Latin-1 era)                                     |

`text/uri-list` is excluded outbound — it carries local file paths that are meaningless on the far end. Inbound, the agent still applies it as a file list.

The agent MUST NOT sync the X11 `PRIMARY` selection (middle-click "select-to-copy") — only `CLIPBOARD` is synced, to avoid sync floods.

## Browser edge

The [Async Clipboard API](https://developer.mozilla.org/en-US/docs/Web/API/Clipboard/write) only accepts `text/plain`, `text/html`, `image/png` (mandatory) plus `text/uri-list` / `image/svg+xml` (optional) natively; `ClipboardItem` construction throws on anything else unless the type is prefixed with the literal `"web "` (trailing space included), e.g. `"web image/jpeg"`.

That restriction is the **frontend's** job to honor, at the `ClipboardItem` boundary: wrap non-API MIMEs in the `"web "` prefix when writing into the browser clipboard, and strip it again when announcing browser-side content. The `"web "` prefix itself never appears on the wire (`is_valid_mime` rejects it — the space fails the token rule).

Frontends that predate generic MIME support silently drop representations that wouldn't pass `ClipboardItem` construction, so a newer agent degrades gracefully against an older web UI — no protocol version bump is needed.
