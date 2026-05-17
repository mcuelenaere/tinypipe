// swift-tools-version: 5.9
//
// Local SPM package for the macOS tinypipe app. Three targets:
//
//   - TinypipeCore (binaryTarget): the universal staticlib + headers
//     produced by `scripts/build-xcframework.sh`. Must exist before
//     `swift build` will resolve. Run the script once after `cargo build`
//     output changes.
//   - TinypipeCoreSwift (Swift target): the swift-bridge generated wrapper
//     Sources (SwiftBridgeCore.swift + TinypipeCore.swift). The build
//     script copies them in; they're gitignored.
//   - TinypipeApp (executableTarget): the hand-written SwiftUI app
//     (MenuBarExtra, pair window, settings window).

import PackageDescription

let package = Package(
    name: "TinypipeApp",
    platforms: [
        // MenuBarExtra requires macOS 13+, @Observable requires macOS 14+.
        .macOS(.v14),
    ],
    products: [
        .executable(name: "TinypipeApp", targets: ["TinypipeApp"]),
    ],
    targets: [
        .binaryTarget(
            name: "TinypipeCore",
            path: "TinypipeCore.xcframework"
        ),
        .target(
            name: "TinypipeCoreSwift",
            dependencies: ["TinypipeCore"],
            path: "Sources/TinypipeCoreSwift"
        ),
        .executableTarget(
            name: "TinypipeApp",
            dependencies: ["TinypipeCoreSwift"],
            path: "Sources/TinypipeApp"
        ),
    ]
)
