#!/usr/bin/env bash
#
# Build a release-mode TinypipeApp.app — and, with --dmg, wrap it in a
# distributable disk image.
#
# Usage:
#   ./build-app.sh          → platforms/macos/dist/TinypipeApp.app
#   ./build-app.sh --dmg    → …plus platforms/macos/dist/Tinypipe-<ver>.dmg
#
# Plain build:
#   1. Rebuilds TinypipeFFI Swift Package with the universal release Rust
#      staticlib (calls build-macos-package.sh release).
#   2. Regenerates TinypipeApp.xcodeproj from project.yml.
#   3. Runs `xcodebuild build` with -configuration Release.
#   4. Copies the resulting .app from DerivedData/ to dist/ (ad-hoc signed).
#
# --dmg additionally:
#   5. (optional) re-signs with a Developer ID identity + hardened runtime.
#   6. Builds the .dmg via create-dmg (nice layout) or hdiutil (plain).
#   7. (optional) notarizes the .dmg + staples the ticket.
#
# Signing & notarization are OFF by default — the produced .dmg is unsigned /
# ad-hoc, which is fine for local use but Gatekeeper-blocked on other Macs
# (right-click → Open, or `xattr -dr com.apple.quarantine TinypipeApp.app`).
# To turn them on later (needs a paid Apple Developer account), export:
#
#   MACOS_DEVELOPER_ID="Developer ID Application: Your Name (TEAMID)"
#   APPLE_ID="you@example.com"        # notarization only
#   APPLE_TEAM_ID="TEAMID"            # notarization only
#   APPLE_APP_PASSWORD="app-specific" # notarization only (app-specific pw)
#
# Nothing else changes — the same script signs + notarizes when those are set.
#
# Versus Xcode's Archive:
#   The "Product → Archive" command in Xcode produces a .xcarchive —
#   a wrapper around the .app plus dSYMs + signing metadata, designed
#   for the App Store / Developer-ID notarization flow. To extract a
#   plain .app from an existing .xcarchive without this script:
#     Window → Organizer → select archive → Distribute App → Copy App.

set -euo pipefail

BUILD_DMG=0
case "${1:-}" in
    --dmg) BUILD_DMG=1 ;;
    "") ;;
    *) echo "usage: $0 [--dmg]" >&2; exit 1 ;;
esac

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

# Extract the debug symbols, then strip the shipped binary. dsymutil links
# the DWARF referenced by the binary's debug map — the Swift objects plus
# the Rust staticlib (which carries line tables when the build ran with
# CARGO_PROFILE_RELEASE_DEBUG, as the release workflow sets) — into a
# standalone .dSYM that CI publishes for post-hoc symbolication. Must stay
# ahead of the codesign below: strip invalidates signatures.
APP_BIN="$APP_DST/Contents/MacOS/TinypipeApp"
echo "==> Extracting dSYM and stripping $APP_BIN"
rm -rf "$DIST/TinypipeApp.dSYM"
dsymutil "$APP_BIN" -o "$DIST/TinypipeApp.dSYM"
strip "$APP_BIN"

# Re-codesign the copy so its embedded xcframework + dylibs stay valid
# under the new path (and to re-seal the stripped binary). Ad-hoc only;
# safe to no-op if codesign isn't on PATH.
if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "$APP_DST" >/dev/null
fi

if [[ "$BUILD_DMG" -eq 0 ]]; then
    echo
    echo "==> Done"
    echo
    echo "Built: $APP_DST"
    echo
    echo "Drag into /Applications to install, or run directly:"
    echo "  open \"$APP_DST\""
    exit 0
fi

# ---------------------------- --dmg from here ------------------------------

# Developer ID signing (env-gated). Hardened runtime (--options runtime) is
# required for notarization to pass.
if [[ -n "${MACOS_DEVELOPER_ID:-}" ]]; then
    echo "==> Signing with Developer ID: $MACOS_DEVELOPER_ID"
    codesign --force --deep --options runtime --timestamp \
             --sign "$MACOS_DEVELOPER_ID" "$APP_DST"
fi

VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' \
           "$APP_DST/Contents/Info.plist" 2>/dev/null || echo 0.0.0)"
DMG="$DIST/Tinypipe-$VERSION.dmg"
rm -f "$DMG"

# Stage the .app in its own dir so the dmg contains exactly the app (+ an
# /Applications drop target). Prefer create-dmg for the nicer window layout;
# fall back to hdiutil (no AppleScript / GUI session needed).
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp -R "$APP_DST" "$STAGE/"

build_with_hdiutil() {
    echo "==> Building disk image with hdiutil"
    ln -sf /Applications "$STAGE/Applications"
    hdiutil create -volname "tinypipe $VERSION" -srcfolder "$STAGE" \
            -ov -format UDZO "$DMG"
}

if command -v create-dmg >/dev/null 2>&1; then
    echo "==> Building disk image with create-dmg"
    # create-dmg returns non-zero if it can't drive Finder (e.g. headless);
    # fall back to a plain image so CI never hard-fails on cosmetics.
    if ! create-dmg \
            --volname "tinypipe $VERSION" \
            --window-size 600 360 \
            --icon-size 100 \
            --icon "TinypipeApp.app" 160 185 \
            --app-drop-link 440 185 \
            --hide-extension "TinypipeApp.app" \
            "$DMG" "$STAGE"; then
        echo "warn: create-dmg failed; falling back to hdiutil" >&2
        rm -f "$DMG"
        build_with_hdiutil
    fi
else
    build_with_hdiutil
fi

# Notarize + staple (env-gated; requires a Developer-ID-signed app above).
if [[ -n "${APPLE_ID:-}" && -n "${APPLE_TEAM_ID:-}" && -n "${APPLE_APP_PASSWORD:-}" ]]; then
    echo "==> Notarizing $DMG (this can take a few minutes)"
    xcrun notarytool submit "$DMG" \
          --apple-id "$APPLE_ID" \
          --team-id "$APPLE_TEAM_ID" \
          --password "$APPLE_APP_PASSWORD" \
          --wait
    echo "==> Stapling ticket"
    xcrun stapler staple "$DMG"
fi

echo
echo "==> Done"
echo "Built: $DMG"
if [[ -z "${MACOS_DEVELOPER_ID:-}" ]]; then
    echo
    echo "NOTE: unsigned/ad-hoc build. On another Mac, Gatekeeper will block it:"
    echo "  right-click the app → Open, or after copying to /Applications run"
    echo "  xattr -dr com.apple.quarantine /Applications/TinypipeApp.app"
fi
