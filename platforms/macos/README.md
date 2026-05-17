# tinypipe — macOS app

SwiftUI menu-bar app that links the Rust `tinypipe-core` agent via an
`xcframework` produced by [swift-bridge](https://github.com/chinedufn/swift-bridge).

## Quick start

```bash
# 1. From the repo root: build the universal staticlib + xcframework and
#    refresh the generated Swift wrappers.
./platforms/macos/scripts/build-xcframework.sh

# 2. From this directory: build and run the SwiftUI app.
cd platforms/macos
swift run TinypipeApp
```

The menu-bar icon appears under the right side of the menu bar. Click it to
see the connection state; choose **Pair…** to open the pair window.

Set the JetKVM web UI's clipboard-sync token, then click **Type token to host**
on the JetKVM side — the 52-character base32 token gets typed into the focused
text field. Click **Submit** (or just wait — the token is also validated on
Enter), and the agent transitions to **Connected**.

## Layout

```
platforms/macos/
├── Package.swift                       # SPM manifest (3 targets, see below)
├── TinypipeCore.xcframework/           # built by build-xcframework.sh (gitignored)
├── Sources/
│   ├── TinypipeCoreSwift/              # swift-bridge generated wrappers
│   │   ├── Placeholder.swift           # the only file checked in
│   │   ├── SwiftBridgeCore.swift       # produced by build-xcframework.sh (gitignored)
│   │   └── TinypipeCore.swift          # produced by build-xcframework.sh (gitignored)
│   └── TinypipeApp/                    # the SwiftUI app
│       ├── TinypipeApp.swift           # @main, MenuBarExtra, Window scenes
│       ├── AgentObservable.swift       # @Observable wrapper over AgentHandle
│       ├── PairWindow.swift            # focused TextField for the typed token
│       └── SettingsWindow.swift        # autostart toggle + status pane
└── scripts/
    └── build-xcframework.sh            # cargo + lipo + xcodebuild → xcframework
```

The three SPM targets:

| Target              | Kind             | Source                                        |
|---------------------|------------------|-----------------------------------------------|
| `TinypipeCore`      | `binaryTarget`   | `TinypipeCore.xcframework` on disk            |
| `TinypipeCoreSwift` | `target`         | `Sources/TinypipeCoreSwift/*.swift`           |
| `TinypipeApp`       | `executableTarget` | `Sources/TinypipeApp/*.swift`               |

## Rebuilding after Rust changes

If you touch any file under `crates/tinypipe-core/`, re-run
`./platforms/macos/scripts/build-xcframework.sh` to refresh the staticlib +
generated wrappers. SPM will then see new symbol versions next time you
`swift build`.

## Open follow-ups

- LSUIElement-enabled `.app` bundle (`swift run` works for dev but produces a
  Dock-icon-bearing process). The plan calls for a post-build script that
  copies the executable into `TinypipeApp.app/Contents/MacOS/` with a proper
  `Info.plist`.
- Code-signing + notarization scripts (deferred to the packaging step).
- macOS `SMAppService` integration (currently we use the `auto-launch`
  crate's AppleScript Login Items path; macOS 13+ surfaces login items
  through `SMAppService` for a more polished UX).
