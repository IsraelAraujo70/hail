#!/usr/bin/env bash
# Builds a universal (Apple silicon + Intel) "Voice Browser.app" into dist/, ad-hoc signed.
# Run on macOS with both Rust targets installed:
#   rustup target add aarch64-apple-darwin x86_64-apple-darwin
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP="dist/Voice Browser.app"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --locked --target "$target"
done

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/voice-browser" \
  target/aarch64-apple-darwin/release/voice-browser \
  target/x86_64-apple-darwin/release/voice-browser
sed "s/__VERSION__/$VERSION/g" packaging/Info.plist > "$APP/Contents/Info.plist"

ICONSET=$(mktemp -d)/AppIcon.iconset
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

codesign --force --deep --sign - "$APP"
(cd dist && rm -f Voice-Browser-macOS.zip && ditto -c -k --keepParent "Voice Browser.app" Voice-Browser-macOS.zip)
echo "built $APP ($(du -sh "$APP" | cut -f1)) and dist/Voice-Browser-macOS.zip"
