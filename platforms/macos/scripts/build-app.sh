#!/usr/bin/env bash
#
# Build a release-mode TinypipeApp.app at platforms/macos/dist/TinypipeApp.app.
#
# What you get:
#   platforms/macos/dist/TinypipeApp.app  — runnable on this machine.
#                                            Drag into /Applications to install.
#
# This script:
#   1. Rebuilds TinypipeFFI Swift Package with the universal release Rust
#      staticlib (calls build-macos-package.sh release).
#   2. Regenerates TinypipeApp.xcodeproj from project.yml.
#   3. Runs `xcodebuild build` with -configuration Release.
#   4. Copies the resulting .app from DerivedData/ to dist/.
#
# Versus Xcode's Archive:
#   The "Product → Archive" command in Xcode produces a .xcarchive —
#   a wrapper around the .app plus dSYMs + signing metadata, designed
#   for the App Store / Developer-ID notarization flow. To extract a
#   plain .app from an existing .xcarchive without this script:
#     Window → Organizer → select archive → Distribute App → Copy App.
#
# Signing:
#   project.yml currently sets CODE_SIGN_IDENTITY="-" (ad-hoc local).
#   The resulting .app runs on the same machine fine, but Gatekeeper
#   on a different Mac will block it. Distribution to other Macs needs
#   Developer ID signing + notarization (out of scope here).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
MACOS_DIR="$REPO_ROOT/platforms/macos"
DERIVED="$MACOS_DIR/DerivedData"
DIST="$MACOS_DIR/dist"

echo "==> Building TinypipeFFI Swift Package (release)"
"$SCRIPT_DIR/build-macos-package.sh" release

echo "==> Regenerating TinypipeApp.xcodeproj from project.yml"
( cd "$MACOS_DIR" && xcodegen generate )

echo "==> Building TinypipeApp (Release, universal arm64 + x86_64)"
# ONLY_ACTIVE_ARCH=NO + explicit ARCHS forces a universal Swift binary;
# the Rust staticlib inside the xcframework is already lipo'd universal.
xcodebuild \
  -project "$MACOS_DIR/TinypipeApp.xcodeproj" \
  -scheme TinypipeApp \
  -configuration Release \
  -derivedDataPath "$DERIVED" \
  ARCHS="arm64 x86_64" \
  ONLY_ACTIVE_ARCH=NO \
  build

APP_SRC="$DERIVED/Build/Products/Release/TinypipeApp.app"
APP_DST="$DIST/TinypipeApp.app"

if [[ ! -d "$APP_SRC" ]]; then
    echo "error: expected .app not found at $APP_SRC" >&2
    exit 1
fi

mkdir -p "$DIST"
rm -rf "$APP_DST"
cp -R "$APP_SRC" "$APP_DST"

# Re-codesign the copy so its embedded xcframework + dylibs stay valid
# under the new path. Ad-hoc only; safe to no-op if codesign isn't on PATH.
if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "$APP_DST" >/dev/null
fi

echo
echo "==> Done"
echo
echo "Built: $APP_DST"
echo
echo "Drag into /Applications to install, or run directly:"
echo "  open \"$APP_DST\""
