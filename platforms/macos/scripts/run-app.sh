#!/usr/bin/env bash
#
# Build the SwiftUI app, wrap it in a minimal .app bundle so macOS Launch
# Services treats it as a proper menu-bar application (status item shows up,
# LSUIElement hides the Dock icon), and launch it foregrounded so stderr stays
# attached to the terminal.
#
# A bare `swift run TinypipeApp` produces a bundle-less Mach-O binary; without
# an Info.plist, NSStatusBar refuses to create a status item — so the icon
# never appears. The bundle layout we produce is intentionally minimal: just
# enough for Launch Services to register the app.
#
# Usage:
#   ./platforms/macos/scripts/run-app.sh                # debug build (default)
#   ./platforms/macos/scripts/run-app.sh release        # release build
#
# Side-effect outputs (inside swift's `.build/`, gitignored):
#   .build/<arch>-apple-macosx/<cfg>/TinypipeApp.app/Contents/Info.plist
#   .build/<arch>-apple-macosx/<cfg>/TinypipeApp.app/Contents/MacOS/TinypipeApp

set -euo pipefail

CONFIG="${1:-debug}"
case "$CONFIG" in
    debug|release) ;;
    *) echo "usage: $0 [debug|release]"; exit 1 ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MACOS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$MACOS_DIR"

echo "==> swift build (${CONFIG})"
if [[ "$CONFIG" = "release" ]]; then
    swift build -c release
    BIN_DIR="$(swift build -c release --show-bin-path)"
else
    swift build
    BIN_DIR="$(swift build --show-bin-path)"
fi
BINARY="$BIN_DIR/TinypipeApp"
if [[ ! -x "$BINARY" ]]; then
    echo "error: expected built binary at $BINARY, not found" >&2
    exit 1
fi

APP_BUNDLE="$BIN_DIR/TinypipeApp.app"
APP_MACOS="$APP_BUNDLE/Contents/MacOS"
APP_INFO="$APP_BUNDLE/Contents/Info.plist"

echo "==> Assembling $APP_BUNDLE"
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_MACOS"
# Copy rather than symlink so `codesign` (later) sees a real file. For dev
# iteration the extra copy is cheap.
cp "$BINARY" "$APP_MACOS/TinypipeApp"

cat > "$APP_INFO" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>TinypipeApp</string>
    <key>CFBundleIdentifier</key>
    <string>app.tinypipe</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>tinypipe</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>tinypipe contributors</string>
</dict>
</plist>
EOF
plutil -lint "$APP_INFO" >/dev/null

echo "==> Launching $APP_MACOS/TinypipeApp"
echo "    (Ctrl-C to stop. Status item appears in the right side of the menu bar.)"
echo
exec "$APP_MACOS/TinypipeApp"
