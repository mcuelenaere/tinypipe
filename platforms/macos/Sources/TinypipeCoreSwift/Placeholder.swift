//
//  Placeholder.swift
//
//  Two jobs:
//    1. Make the `TinypipeCoreSwift` SPM target have at least one source file
//       so it resolves before `scripts/build-xcframework.sh` has produced the
//       real bindings.
//    2. Re-export the C symbols from the `TinypipeCore` binary target so the
//       swift-bridge generated Swift wrappers (SwiftBridgeCore.swift,
//       TinypipeCore.swift — both gitignored, dropped in by the build script)
//       see `RustStr` / `RustString` / `__swift_bridge__$…` / `__private__Option*`
//       without each generated file needing its own `import TinypipeCore`.
//
//  The build flow is documented in `platforms/macos/README.md`. Trying to
//  `swift build` without first running the build script fails at link time
//  with "Undefined symbol: _$swift_bridge…" — that's the signal that the
//  generated sources are missing.

@_exported import TinypipeCore
