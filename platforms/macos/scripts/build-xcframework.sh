#!/usr/bin/env bash
#
# Build TinypipeCore.xcframework from the tinypipe-core staticlib + swift-bridge
# generated Swift sources. The resulting xcframework can be added to an Xcode
# project (Sources → Frameworks, Libraries, and Embedded Content) or consumed
# via Swift Package Manager via a `.binaryTarget`.
#
# Outputs:
#   platforms/macos/build/                          (universal staticlib + bridge sources)
#   platforms/macos/TinypipeCore.xcframework/       (final artifact)
#   platforms/macos/Sources/TinypipeCoreSwift/      (generated Swift wrappers, refreshed)
#
# Usage:
#   ./platforms/macos/scripts/build-xcframework.sh         # release build (default)
#   ./platforms/macos/scripts/build-xcframework.sh debug   # debug build
#
# Requirements:
#   - Xcode command-line tools (xcodebuild, lipo)
#   - Rust toolchain with rustup
#   - Targets aarch64-apple-darwin and x86_64-apple-darwin
#     (rustup target add as-needed; the script installs them automatically)

set -euo pipefail

PROFILE="${1:-release}"
case "$PROFILE" in
    debug|release) ;;
    *) echo "usage: $0 [debug|release]"; exit 1 ;;
esac

# Resolve repo root regardless of where the script is invoked from.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
BUILD_DIR="$REPO_ROOT/platforms/macos/build"
XCFRAMEWORK="$REPO_ROOT/platforms/macos/TinypipeCore.xcframework"
GENERATED="$REPO_ROOT/crates/tinypipe-core/generated"

cd "$REPO_ROOT"

echo "==> Ensuring rust targets are installed"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
    if ! rustup target list --installed | grep -q "^$target$"; then
        rustup target add "$target"
    fi
done

CARGO_FLAGS=(--package tinypipe-core --features swift)
case "$PROFILE" in
    release) CARGO_FLAGS+=(--release); BUILD_SUBDIR="release" ;;
    debug)   BUILD_SUBDIR="debug" ;;
esac

# Pin the deployment target to match Package.swift's .macOS(.v14) so the
# linker doesn't warn about "object file was built for newer 'macOS' version
# than being linked". Bump in lockstep with the SPM platform line.
export MACOSX_DEPLOYMENT_TARGET=14.0

echo "==> Building tinypipe-core staticlib for aarch64-apple-darwin"
cargo build "${CARGO_FLAGS[@]}" --target aarch64-apple-darwin

echo "==> Building tinypipe-core staticlib for x86_64-apple-darwin"
cargo build "${CARGO_FLAGS[@]}" --target x86_64-apple-darwin

# Wipe + recreate build dirs.
rm -rf "$BUILD_DIR" "$XCFRAMEWORK"
mkdir -p "$BUILD_DIR/universal"
mkdir -p "$BUILD_DIR/headers"

echo "==> Producing universal staticlib via lipo"
lipo -create \
    "target/aarch64-apple-darwin/$BUILD_SUBDIR/libtinypipe_core.a" \
    "target/x86_64-apple-darwin/$BUILD_SUBDIR/libtinypipe_core.a" \
    -output "$BUILD_DIR/universal/libtinypipe_core.a"

echo "==> Staging swift-bridge generated headers"
# Modulemap so Swift can `import TinypipeCore` against the staticlib's headers.
cat > "$BUILD_DIR/headers/module.modulemap" <<EOF
module TinypipeCore {
    header "SwiftBridgeCore.h"
    header "TinypipeCore.h"
    export *
}
EOF
cp "$GENERATED/SwiftBridgeCore.h" "$BUILD_DIR/headers/"
cp "$GENERATED/TinypipeCore/TinypipeCore.h" "$BUILD_DIR/headers/"

echo "==> Assembling TinypipeCore.xcframework"
xcodebuild -create-xcframework \
    -library "$BUILD_DIR/universal/libtinypipe_core.a" \
    -headers "$BUILD_DIR/headers" \
    -output "$XCFRAMEWORK"

# Refresh the Swift bridge sources consumed by the SPM TinypipeCoreSwift target.
SWIFT_TARGET_DIR="$REPO_ROOT/platforms/macos/Sources/TinypipeCoreSwift"
echo "==> Refreshing Swift bridge sources at $SWIFT_TARGET_DIR"
mkdir -p "$SWIFT_TARGET_DIR"
cp "$GENERATED/SwiftBridgeCore.swift" "$SWIFT_TARGET_DIR/"
cp "$GENERATED/TinypipeCore/TinypipeCore.swift" "$SWIFT_TARGET_DIR/"

echo "==> Done"
echo
echo "Artifacts:"
echo "  $XCFRAMEWORK"
echo "  $SWIFT_TARGET_DIR/SwiftBridgeCore.swift"
echo "  $SWIFT_TARGET_DIR/TinypipeCore.swift"
echo
echo "Next: from platforms/macos/, run \`swift run TinypipeApp\`"
