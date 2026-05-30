#!/usr/bin/env bash
#
# Regenerate every platform icon raster from assets/icon.svg.
#
# Outputs (all committed to the repo so builds don't depend on running this):
#   Linux   assets/icons/hicolor/<size>x<size>/apps/app.tinypipe.png   (deb/rpm assets)
#   Windows platforms/windows/resources/tinypipe.ico                   (embedded in the exe)
#   macOS   platforms/macos/TinypipeApp/Assets.xcassets/AppIcon.appiconset/*.png + Contents.json
#
# Re-run after editing assets/icon.svg (or drop a real design into icon.svg first).
#
# Requirements:
#   - An SVG rasterizer: rsvg-convert (best), inkscape, resvg, or ImageMagick
#     (`magick`/`convert`) as a fallback. ImageMagick is fine for the
#     fill-only placeholder; install librsvg for pixel-perfect rendering of a
#     more complex design.
#   - ImageMagick for the multi-resolution .ico.
#
# CI install hints:
#   Ubuntu : sudo apt-get install -y librsvg2-bin imagemagick
#   macOS  : brew install librsvg imagemagick   (iconutil/sips ship with Xcode)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
SVG="$SCRIPT_DIR/icon.svg"

HICOLOR="$SCRIPT_DIR/icons/hicolor"
WIN_ICO="$REPO_ROOT/platforms/windows/resources/tinypipe.ico"
# Lives inside the Swift sources dir so xcodegen folds it into the app target
# automatically (project.yml `sources: Sources/TinypipeApp`).
XCASSETS="$REPO_ROOT/platforms/macos/Sources/TinypipeApp/Assets.xcassets"
APPICONSET="$XCASSETS/AppIcon.appiconset"

# Pick an ImageMagick entrypoint (v7 `magick`, v6 `convert`).
if command -v magick >/dev/null 2>&1; then IM=(magick)
elif command -v convert >/dev/null 2>&1; then IM=(convert)
else echo "error: ImageMagick (magick/convert) is required" >&2; exit 1
fi

# render_svg <size> <out.png> — rasterize the master SVG to a square PNG.
render_svg() {
    local size="$1" out="$2"
    mkdir -p "$(dirname "$out")"
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert -w "$size" -h "$size" "$SVG" -o "$out"
    elif command -v inkscape >/dev/null 2>&1; then
        inkscape "$SVG" --export-type=png --export-filename="$out" \
                 -w "$size" -h "$size" >/dev/null 2>&1
    elif command -v resvg >/dev/null 2>&1; then
        resvg -w "$size" -h "$size" "$SVG" "$out"
    else
        # -depth 8 + color-type=6: emit straight 8bpp truecolor RGBA (no 16-bit,
        # no palette). tray-icon's Icon::from_rgba and the embedded `png` decode
        # in linux_impl.rs assume plain RGBA8; ImageMagick would otherwise
        # palette-optimize or keep 16-bit.
        "${IM[@]}" -background none "$SVG" -resize "${size}x${size}" \
                   -depth 8 -define png:color-type=6 "$out"
    fi
}

echo "==> Master raster (1024)"
MASTER="$(mktemp -t tinypipe-icon-XXXX).png"
trap 'rm -f "$MASTER"' EXIT
render_svg 1024 "$MASTER"

echo "==> Linux hicolor PNGs"
rm -rf "$HICOLOR"
for s in 16 22 24 32 48 64 128 256 512; do
    out="$HICOLOR/${s}x${s}/apps/app.tinypipe.png"
    render_svg "$s" "$out"
done

echo "==> Windows multi-resolution .ico"
mkdir -p "$(dirname "$WIN_ICO")"
"${IM[@]}" "$MASTER" -depth 8 -define icon:auto-resize=256,128,64,48,32,24,16 "$WIN_ICO"

echo "==> macOS AppIcon.appiconset"
mkdir -p "$APPICONSET"
# Asset-catalog root manifest (Xcode expects one at the .xcassets root).
cat > "$XCASSETS/Contents.json" <<'JSON'
{
  "info" : { "author" : "xcode", "version" : 1 }
}
JSON
# macOS app-icon matrix: (filename : pixel size)
declare -a MAC=(
    "icon_16x16.png:16"      "icon_16x16@2x.png:32"
    "icon_32x32.png:32"      "icon_32x32@2x.png:64"
    "icon_128x128.png:128"   "icon_128x128@2x.png:256"
    "icon_256x256.png:256"   "icon_256x256@2x.png:512"
    "icon_512x512.png:512"   "icon_512x512@2x.png:1024"
)
for entry in "${MAC[@]}"; do
    render_svg "${entry##*:}" "$APPICONSET/${entry%%:*}"
done

cat > "$APPICONSET/Contents.json" <<'JSON'
{
  "images" : [
    { "idiom" : "mac", "scale" : "1x", "size" : "16x16",   "filename" : "icon_16x16.png" },
    { "idiom" : "mac", "scale" : "2x", "size" : "16x16",   "filename" : "icon_16x16@2x.png" },
    { "idiom" : "mac", "scale" : "1x", "size" : "32x32",   "filename" : "icon_32x32.png" },
    { "idiom" : "mac", "scale" : "2x", "size" : "32x32",   "filename" : "icon_32x32@2x.png" },
    { "idiom" : "mac", "scale" : "1x", "size" : "128x128", "filename" : "icon_128x128.png" },
    { "idiom" : "mac", "scale" : "2x", "size" : "128x128", "filename" : "icon_128x128@2x.png" },
    { "idiom" : "mac", "scale" : "1x", "size" : "256x256", "filename" : "icon_256x256.png" },
    { "idiom" : "mac", "scale" : "2x", "size" : "256x256", "filename" : "icon_256x256@2x.png" },
    { "idiom" : "mac", "scale" : "1x", "size" : "512x512", "filename" : "icon_512x512.png" },
    { "idiom" : "mac", "scale" : "2x", "size" : "512x512", "filename" : "icon_512x512@2x.png" }
  ],
  "info" : { "author" : "xcode", "version" : 1 }
}
JSON

echo
echo "==> Done. Regenerated:"
echo "   $HICOLOR/<size>/apps/app.tinypipe.png"
echo "   $WIN_ICO"
echo "   $APPICONSET/ (10 PNGs + Contents.json)"
