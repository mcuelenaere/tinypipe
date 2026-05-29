# tinypipe

Host-side clipboard sync agent for [JetKVM](https://github.com/jetkvm/kvm), the pocket-sized remote-management board. tinypipe runs on the machine that the JetKVM is plugged into and mirrors the clipboard in both directions between that machine and whoever is operating it through the JetKVM's web UI.

## Why this exists

A JetKVM lets you operate a remote machine as if you were sitting in front of it — video, keyboard, mouse, all over USB on the device side and WebRTC on the operator side. The one thing it can't do natively is share the clipboard, so anything copy-pasteable between the operator's machine and the host has to be retyped. tinypipe closes that gap with a small tray-resident agent on the host: it talks to the JetKVM over the USB-Ethernet link the device already exposes, and the JetKVM relays clipboard events through to the web UI (or any native client speaking the same protocol).

## The name

A *tiny pipe through USB.* The agent is single-purpose — clipboard bytes only, end-to-end through the JetKVM's byte relay — and the channel is a literal USB-Ethernet virtual NIC. The name fits the shape.

## How it works

```
┌──────────────┐    mDNS DNS-SD    ┌──────────────┐                  ┌──────────────┐
│ host OS      │ ←─── discover ─── │ JetKVM       │     WebRTC       │ JetKVM       │
│   tinypipe   │                   │ (clipboard   │  host_bridge     │ web/native   │
│   tray agent │ ── WS over TLS ─→ │  byte relay) │ ←──────────────→ │ client       │
│              │   on CDC-NCM      │              │                  │              │
│              │ ←─── opaque  ───→ │              │ ←─── opaque ───→ │              │
└──────────────┘                   └──────────────┘                  └──────────────┘
```

- **Discovery**: the JetKVM advertises `_jetkvm-agent._tcp.local` via mDNS on its USB-Ethernet interface. The agent browses and resolves a link-local IPv6 address.
- **Transport**: WebSocket over TLS over CDC-NCM (a virtual Ethernet device the JetKVM exposes through USB). A bearer token, persisted in the OS keychain, authenticates the agent at the WS upgrade. The JetKVM never decodes the application bytes — it forwards them verbatim onto a WebRTC data channel.
- **Protocol**: framed proto3 envelopes — `Hello` handshake, then `ClipboardOfferV1` / `RequestV1` / `ResponseV1` with deflate compression and inline-vs-fetch payloads.

Full spec lives in [`crates/tinypipe-protocol/`](crates/tinypipe-protocol/).

## Workspace layout

| Crate                                                   | Role                                                                                                                                          |
| ------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| [`crates/tinypipe-protocol`](crates/tinypipe-protocol/) | Wire protocol — proto3 schema, generated Rust bindings, token format, compression, MIME helpers. **Authoritative for the protocol.**          |
| [`crates/tinypipe-core`](crates/tinypipe-core/)         | Agent runtime — mDNS discovery, TLS+WS transport, clipboard offer/request state machine, OS clipboard bridge, keychain token, autostart.      |
| [`platforms/macos`](platforms/macos/)                   | SwiftUI menu-bar app driven by `tinypipe-core` via [swift-bridge](https://github.com/chinedufn/swift-bridge) FFI.                             |
| [`platforms/linux`](platforms/linux/)                   | GTK4 windows + `tray-icon` (libayatana-appindicator) tray agent.                                                                              |
| [`platforms/windows`](platforms/windows/)               | Win32 tray agent on `native-windows-gui`.                                                                                                     |

The two `crates/*` library crates build cross-platform; the three `platforms/*` binaries are excluded from the workspace default build because each only makes sense on its own target.

## Build & run

The libraries (any host):

```bash
cargo build           # tinypipe-protocol + tinypipe-core
cargo test
```

The platform apps — see each platform's README for prerequisites and details:

**macOS** ([platforms/macos/README.md](platforms/macos/README.md)) — SwiftUI app, needs Xcode + xcodegen:

```bash
./platforms/macos/scripts/build-macos-package.sh   # Rust → universal staticlib + Swift Package
(cd platforms/macos && xcodegen generate)          # generate TinypipeApp.xcodeproj
open platforms/macos/TinypipeApp.xcodeproj         # …or build via ./platforms/macos/scripts/build-app.sh
```

**Linux** ([platforms/linux/README.md](platforms/linux/README.md)) — GTK4 + libayatana-appindicator:

```bash
cargo run -p tinypipe-linux
```

**Windows** ([platforms/windows/README.md](platforms/windows/README.md)) — native-windows-gui tray:

```powershell
cargo run -p tinypipe-windows
```

## Status

Personal project, alpha. The protocol shape is settling but device-side support isn't yet in the upstream JetKVM firmware — tinypipe currently pairs with a fork that adds the relay and mDNS advertisement.
