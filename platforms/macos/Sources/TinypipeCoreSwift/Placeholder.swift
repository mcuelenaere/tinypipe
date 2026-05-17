//
//  Placeholder.swift
//
//  This file exists only so SPM has at least one source file in the
//  TinypipeCoreSwift target before the swift-bridge generated sources are
//  available. The real bindings — SwiftBridgeCore.swift and TinypipeCore.swift
//  — are gitignored and produced by:
//
//      ./platforms/macos/scripts/build-xcframework.sh
//
//  Run that script once before `swift build`; rerun whenever the Rust bridge
//  module (`crates/tinypipe-core/src/swift_bridge.rs`) changes.
//
//  Trying to `swift run TinypipeApp` without the script having been run will
//  fail at link time with "Undefined symbol: _$swift_bridge…" — that's the
//  signal that the generated sources are missing.

import Foundation

// A no-op declaration so this file is not entirely empty. Removed once the
// real bindings provide real symbols.
internal let _tinypipeCoreSwiftPlaceholder: Void = ()
