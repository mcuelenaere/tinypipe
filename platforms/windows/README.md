# tinypipe — Windows app

Tray-resident agent for Windows, built on `native-windows-gui` (nwg) for the
Win32 UI and the shared `tinypipe-core` crate for HID + clipboard + state
machine + secret storage.

## Quick start (on Windows)

```powershell
# From the repo root:
rustup target add x86_64-pc-windows-msvc
cargo run -p tinypipe-windows
```

Right-click (or left-click) the tray icon to see status + menu items.

## Cross-compiling from macOS / Linux

```bash
brew install mingw-w64                # one-time
rustup target add x86_64-pc-windows-gnu
cargo build -p tinypipe-windows --target x86_64-pc-windows-gnu
```

The resulting `target/x86_64-pc-windows-gnu/debug/tinypipe-windows.exe` can be
copied onto a Windows machine for testing.

`x86_64-pc-windows-msvc` is the production target but cross-compiling to it
from non-Windows requires `cargo-xwin` plus a Windows SDK redistribution; for
dev iteration the GNU toolchain is friction-free.

## Layout

```
platforms/windows/
├── Cargo.toml                # nwg dep is target.cfg(target_os="windows") gated
├── src/
│   ├── main.rs               # entry: tracing init + #[cfg(target_os="windows")] dispatch
│   ├── windows_impl.rs       # nwg-based tray + popup menu + 500ms agent state poll
│   ├── pair_window.rs        # stub (will become a Win32 EDIT-control dialog)
│   └── settings_window.rs    # stub (will become autostart checkbox + status)
└── README.md
```

`platforms/windows` is in the workspace `members` but NOT in
`default-members`, so `cargo build` / `cargo test` from any host won't try
to build it. Build explicitly with `-p tinypipe-windows` (and pick the
appropriate target).

## Open follow-ups

- Real `pair_window.rs`: `nwg::TextInput` for the token + Submit, focused
  on open so the JetKVM web UI's "Type token to host" feature lands its
  keystrokes in the right place.
- Real `settings_window.rs`: status read-out, autostart checkbox driving
  `agent.set_autostart`, "Forget pairing token" button.
- Embed a real `.ico` for the tray (currently uses
  `OemIcon::Information` as a placeholder).
- Distributable packaging: signed installer via WiX (step 9 of the
  overall build plan).
