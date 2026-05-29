# MIME handling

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
