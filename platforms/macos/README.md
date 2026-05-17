# tinypipe — macOS app

SwiftUI menu-bar app that links the Rust `tinypipe-core` agent via a
self-contained Swift Package produced by
[swift-bridge](https://github.com/chinedufn/swift-bridge)'s
`create_package` helper.

Requires a full Xcode install with an active `xcode-select` pointer —
swift-bridge calls `xcodebuild -create-xcframework` internally when
assembling the package. Verify with `xcode-select -p`; switch via
`sudo xcode-select -s /Applications/Xcode.app/Contents/Developer` if it
points at the bare Command Line Tools.

## Quick start

```bash
# 1. From the repo root: build the universal staticlib and assemble the
#    self-contained TinypipeCore Swift Package.
./platforms/macos/scripts/build-macos-package.sh

# 2. From the repo root: build the SwiftUI app, wrap it in a minimal .app
#    bundle (Info.plist with LSUIElement=true) so macOS Launch Services
#    registers it as a menu-bar app, and launch foregrounded so stderr stays
#    in the terminal.
./platforms/macos/scripts/run-app.sh        # debug build (default)
./platforms/macos/scripts/run-app.sh release
```

Why not just `swift run TinypipeApp`? `swift run` produces a bare Mach-O
binary, not an `.app` bundle. Without the surrounding bundle + Info.plist,
NSStatusBar refuses to allocate a status item, so the menu-bar icon never
shows. `run-app.sh` assembles the minimal bundle around the freshly-built
binary at `.build/.../TinypipeApp.app` (gitignored) and launches the
executable inside it.

The menu-bar icon appears under the right side of the menu bar. Click it to
see the connection state; choose **Pair…** to open the pair window.

Set the JetKVM web UI's clipboard-sync token, then click **Type token to host**
on the JetKVM side — the 52-character base32 token gets typed into the focused
text field. Click **Submit** (or just wait — the token is also validated on
Enter), and the agent transitions to **Connected**.

## Layout

```
platforms/macos/
├── Package.swift                       # consumer SPM manifest (one dep, one target)
├── TinypipeCore/                       # auto-generated Swift Package (gitignored)
│   ├── Package.swift                   #   wraps the xcframework + Swift wrappers
│   ├── RustXcframework.xcframework/    #   universal libtinypipe_core.a + headers
│   └── Sources/TinypipeCore/           #   swift-bridge generated Swift wrappers
├── Sources/
│   └── TinypipeApp/                    # the hand-written SwiftUI app
│       ├── TinypipeApp.swift           # @main, MenuBarExtra, Window scenes
│       ├── AgentObservable.swift       # @Observable wrapper over AgentHandle
│       ├── PairWindow.swift            # focused TextField for the typed token
│       └── SettingsWindow.swift        # autostart toggle + status pane
└── scripts/
    ├── build-macos-package.sh          # cargo + lipo + create_package → TinypipeCore/
    └── run-app.sh                      # swift build + .app bundle + foregrounded launch
```

## Rebuilding after Rust changes

If you touch any file under `crates/tinypipe-core/`, re-run
`./platforms/macos/scripts/build-macos-package.sh` to refresh the staticlib +
generated wrappers. SPM picks up the regenerated `TinypipeCore` package on the
next `swift build`.

## Open follow-ups

- Distributable `.app` (signed + notarized). The dev-time bundle that
  `run-app.sh` builds is unsigned and lives under `.build/`; the packaging
  step will copy/sign it into a distributable location.
- Code-signing + notarization scripts (deferred to the packaging step).
- macOS `SMAppService` integration (currently we use the `auto-launch`
  crate's AppleScript Login Items path; macOS 13+ surfaces login items
  through `SMAppService` for a more polished UX).
