#!/usr/bin/env bash
#
# Build the TinypipeFFI Swift Package — the auto-generated leaf consumed by
# the hand-written TinypipeCore Swift Package, which in turn is what the
# TinypipeApp Xcode target imports.
#
# Outputs:
#   platforms/macos/build/universal/libtinypipe_macos_ffi.a   (lipo'd staticlib)
#   platforms/macos/TinypipeFFI/                              (auto-gen pkg)
#     ├── Package.swift
#     ├── RustXcframework.xcframework/
#     └── Sources/TinypipeFFI/                                (generated Swift)
#
# Usage:
#   ./platforms/macos/scripts/build-macos-package.sh         # release (default)
#   ./platforms/macos/scripts/build-macos-package.sh debug   # debug
#
# Requirements:
#   - macOS Command Line Tools (`lipo`)
#   - Full Xcode (`xcodebuild`) + active xcode-select pointer — swift-bridge's
#     create_package shells out to `xcodebuild -create-xcframework` internally.
#   - Rust toolchain with rustup; aarch64- and x86_64-apple-darwin targets
#     (this script installs them on demand).

set -euo pipefail

PROFILE="${1:-release}"
case "$PROFILE" in
    debug|release) ;;
    *) echo "usage: $0 [debug|release]"; exit 1 ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
BUILD_DIR="$REPO_ROOT/platforms/macos/build"
PACKAGE_DIR="$REPO_ROOT/platforms/macos/TinypipeFFI"

cd "$REPO_ROOT"

echo "==> Ensuring rust targets are installed"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
    if ! rustup target list --installed | grep -q "^$target$"; then
        rustup target add "$target"
    fi
done

CARGO_FLAGS=(--package tinypipe-macos-ffi)
case "$PROFILE" in
    release) CARGO_FLAGS+=(--release); BUILD_SUBDIR="release" ;;
    debug)   BUILD_SUBDIR="debug" ;;
esac

# Pin the deployment target to match Package.swift's .macOS(.v14). Without
# this the staticlib is built against the host SDK and the linker warns
# about a too-new platform version.
export MACOSX_DEPLOYMENT_TARGET=14.0

# Wipe the swift-bridge codegen output before the per-arch cargo builds.
# Leftover subdirs from a previously-different PACKAGE_NAME can otherwise
# shadow the new one when `create_package` copies files into the Swift
# Package. We also `touch` build.rs so cargo re-runs it even when its
# real inputs haven't changed — cargo only tracks `cargo:rerun-if-changed`
# files + OUT_DIR, not our out-of-tree `generated/` directory, so a stale
# release cache would otherwise skip regenerating it.
rm -rf "$REPO_ROOT/platforms/macos/ffi/generated"
touch "$REPO_ROOT/platforms/macos/ffi/build.rs"

echo "==> Building tinypipe-macos-ffi staticlib for aarch64-apple-darwin"
cargo build "${CARGO_FLAGS[@]}" --target aarch64-apple-darwin

echo "==> Building tinypipe-macos-ffi staticlib for x86_64-apple-darwin"
cargo build "${CARGO_FLAGS[@]}" --target x86_64-apple-darwin

rm -rf "$BUILD_DIR" "$PACKAGE_DIR"
mkdir -p "$BUILD_DIR/universal"

echo "==> Producing universal staticlib via lipo"
UNIVERSAL_LIB="$BUILD_DIR/universal/libtinypipe_macos_ffi.a"
lipo -create \
    "target/aarch64-apple-darwin/$BUILD_SUBDIR/libtinypipe_macos_ffi.a" \
    "target/x86_64-apple-darwin/$BUILD_SUBDIR/libtinypipe_macos_ffi.a" \
    -output "$UNIVERSAL_LIB"

echo "==> Packaging TinypipeFFI Swift Package via swift_bridge_build::create_package"
EXAMPLE_FLAGS=(--package tinypipe-macos-ffi --example build-macos-package)
case "$PROFILE" in release) EXAMPLE_FLAGS+=(--release) ;; esac
cargo run "${EXAMPLE_FLAGS[@]}" -- "$UNIVERSAL_LIB"

echo "==> Done"
echo
echo "Artifacts:"
echo "  $PACKAGE_DIR"
echo
echo "Next: open TinypipeApp.xcodeproj and hit Run, or:"
echo "  xcodebuild -project TinypipeApp.xcodeproj -scheme TinypipeApp \\"
echo "             -configuration Debug -derivedDataPath ./DerivedData"
