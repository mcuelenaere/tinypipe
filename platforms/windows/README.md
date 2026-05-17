# tinypipe — Windows app

Tray-resident agent for Windows, built on `native-windows-gui` (nwg) for the
Win32 UI and the shared `tinypipe-core` crate for relay transport + clipboard
sync + state machine + secret storage.

## Quick start (on Windows)

```powershell
# From the repo root:
rustup target add x86_64-pc-windows-msvc
cargo run -p tinypipe-windows
```

Right-click (or left-click) the tray icon to see status + menu items.

## How the agent talks to the JetKVM

The JetKVM exposes itself to Windows as a **USB CDC-NCM Ethernet device** —
a virtual NIC with an IPv6 link-local address (`fe80::02xx:xxff:fexx:xxxx`).
The relay listens on **TLS port 7782** at that address on `usb0`. No IPv4,
no DHCP, no mDNS.

On first connect Windows opens the **"Set Network Location"** dialog
("Public", "Private", or "Domain") for the new interface. Pick **Private** —
the firewall profile for Public blocks outbound to non-standard ports by
default and would silently break discovery. The JetKVM relay itself is
point-to-point and unreachable from outside the host.

The agent walks the host's network interfaces (`GetAdaptersAddresses`),
identifies the JetKVM's link-local from the neighbor table
(`GetIpNetTable2`), probes each candidate's `/info`, and connects to its
`/agent` WebSocket with the paired token in `Authorization: Bearer …`. TLS
verification is disabled because USB is point-to-point — the token is the
authenticator.

> Note: the Windows neighbor-table reader is a Phase-7 follow-up;
> currently the Windows build relies on the cached `device_cache` from
> `tinypipe.toml` (populated after a first successful pairing) and on the
> `--target fe80::xxx%iface` smoke flag. First-time pairing without a
> cache will land in a separate commit.

The HID interface from the v1 PoC is gone; no hidapi, no
`Usage Page 0xFF54`.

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
