# tinypipe

Host-side clipboard sync agent for IP-KVM devices. tinypipe runs on the machine that the KVM is plugged into and mirrors the clipboard in both directions between that machine and whoever is operating it through the KVM's web UI.

## Why this exists

An IP-KVM lets you operate a remote machine as if you were sitting in front of it — video, keyboard, mouse, all over USB on the device side and the network on the operator side. The one thing it can't do natively is share the clipboard, so anything copy-pasteable between the operator's machine and the host has to be retyped. tinypipe closes that gap with a small tray-resident agent on the host: it talks to the KVM over the USB-Ethernet link the device already exposes, and the KVM relays clipboard events through to the web UI (or any native client speaking the same protocol).

## The name

A *tiny pipe through USB.* The agent is single-purpose — clipboard bytes only, end-to-end through the KVM's byte relay — and the channel is a literal USB-Ethernet virtual NIC. The name fits the shape.

## How it works

```
┌──────────────┐    mDNS DNS-SD    ┌──────────────┐                  ┌──────────────┐
│ host OS      │ ←─── discover ─── │ KVM device   │     WebRTC       │ KVM          │
│   tinypipe   │                   │ (clipboard   │  host_bridge     │ web/native   │
│   tray agent │ ── WS over TLS ─→ │  byte relay) │ ←──────────────→ │ client       │
│              │   on CDC-NCM      │              │                  │              │
│              │ ←─── opaque  ───→ │              │ ←─── opaque ───→ │              │
└──────────────┘                   └──────────────┘                  └──────────────┘
```

- **Discovery**: the KVM device advertises `_tinypipe-relay._tcp.local` via mDNS on its USB-Ethernet interface. The agent browses and resolves a link-local IPv6 address.
- **Transport**: WebSocket over TLS over CDC-NCM (a virtual Ethernet device the KVM exposes through USB). The KVM never decodes the application bytes — it forwards them verbatim onto a WebRTC data channel, one per agent.
- **Pairing**: nothing to type. The first time a KVM device shows up, tinypipe asks whether to allow it (like macOS's "Allow accessory to connect?") and pins its TLS certificate. The KVM client asks its operator whether to accept the agent, which proves its identity by signing the client's nonce with a per-device key kept in the OS keychain.
- **Protocol**: framed proto3 envelopes — `ClientHello` / `AgentHello` handshake, then `ClipboardOffer` / `DragOffer` with inline small payloads and a shared streaming layer for the rest.

Full spec lives in [`crates/tinypipe-protocol/`](crates/tinypipe-protocol/).

## Device support

The agent is device-agnostic: it speaks mDNS, WSS, and the envelope protocol, nothing vendor-specific. Any IP-KVM that implements the device side of the spec — a byte relay plus the `_tinypipe-relay._tcp` mDNS advertisement — works without agent changes.

| Device | Status |
| ------ | ------ |
| [JetKVM](https://github.com/jetkvm/kvm) | Working, via a firmware fork that adds the relay and mDNS advertisement (not yet upstream). |
| [PiKVM](https://pikvm.org/) | Natural candidate — exposes a USB-gadget Ethernet the same way — but no device-side implementation exists yet. |

## Workspace layout

| Crate                                                   | Role                                                                                                                                          |
| ------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| [`crates/tinypipe-protocol`](crates/tinypipe-protocol/) | Wire protocol — proto3 schema, generated Rust bindings, compression, MIME helpers. **Authoritative for the protocol.**                        |
| [`crates/tinypipe-core`](crates/tinypipe-core/)         | Agent runtime — mDNS discovery, TLS+WS transport, clipboard offer/request state machine, OS clipboard bridge, per-device keys, autostart.     |
| [`platforms/macos`](platforms/macos/)                   | SwiftUI menu-bar app driven by `tinypipe-core` via [swift-bridge](https://github.com/chinedufn/swift-bridge) FFI.                             |
| [`platforms/linux`](platforms/linux/)                   | GTK4 windows + pure-Rust StatusNotifierItem (`ksni`) tray agent.                                                                              |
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

**Linux** ([platforms/linux/README.md](platforms/linux/README.md)) — GTK4 + a pure-Rust StatusNotifierItem tray (`ksni`):

```bash
cargo run -p tinypipe-linux
```

**Windows** ([platforms/windows/README.md](platforms/windows/README.md)) — native-windows-gui tray:

```powershell
cargo run -p tinypipe-windows
```

## Packaging & releases

Pushing a tag (`git tag vX.Y.Z && git push origin vX.Y.Z`) runs
[`.github/workflows/release.yml`](.github/workflows/release.yml), which builds
each platform's installer and attaches them to a **draft** GitHub Release:

| Platform | Artifact                          | Tooling                                                                                              | Signed?                              |
| -------- | --------------------------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------ |
| macOS    | `Tinypipe-<ver>.dmg` (universal)  | `xcodebuild` + `create-dmg` ([build-app.sh --dmg](platforms/macos/scripts/build-app.sh))             | ad-hoc (notarization-ready)          |
| Windows  | `tinypipe-<ver>-x86_64.msi`       | WiX v3 via `cargo-wix` ([wix/main.wxs](platforms/windows/wix/main.wxs))                              | SignPath (free OSS) once configured  |
| Linux    | `.deb` + `.rpm`                   | `cargo-deb` / `cargo-generate-rpm` ([metadata](platforms/linux/Cargo.toml))                          | unsigned                             |

Build any installer locally:

```bash
./platforms/macos/scripts/build-app.sh --dmg # → platforms/macos/dist/Tinypipe-<ver>.dmg
cargo deb -p tinypipe-linux                  # → target/debian/*.deb        (Debian/Ubuntu)
cargo generate-rpm -p platforms/linux        # → target/generate-rpm/*.rpm  (Fedora; run from repo root)
cargo wix -p tinypipe-windows                # → target/wix/*.msi           (on Windows)
```

App icons for every platform are generated from
[`assets/icon.svg`](assets/icon.svg) (a placeholder — drop in a real design and
re-run) by [`assets/generate-icons.sh`](assets/generate-icons.sh). The release
version is single-sourced from `[workspace.package].version`; CI asserts the git
tag and the macOS `MARKETING_VERSION` agree with it.

**Installing the macOS build (unsigned for now):** the `.dmg` isn't notarized
yet, so Gatekeeper blocks it on first launch on another Mac. Right-click the app
→ **Open**, or run `xattr -dr com.apple.quarantine /Applications/TinypipeApp.app`.
Developer-ID signing + notarization slot into `build-app.sh` via env vars once an
Apple Developer account exists — see that script's header.

## Status

Personal project, alpha. The protocol shape is settling but no device ships the relay out of the box yet — see [Device support](#device-support) for what currently works.
