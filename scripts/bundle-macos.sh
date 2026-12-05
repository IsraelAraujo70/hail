#!/usr/bin/env bash
# Builds a universal (Apple silicon + Intel) "Hail.app" into dist/ and zips it twice: Hail-macOS.zip,
# and Voice-Browser-macOS.zip holding the same signed app as "Voice Browser.app", the asset and folder
# that installs from before the rename (0.1.x) look for when they update.
# Signed with the "Voice Browser Release" identity so macOS permissions (microphone, Keychain) and
# the auto-updater survive updates: VB_SIGNING_KEYCHAIN in CI, else the dedicated local keychain
# (see README "Release signing"), else ad-hoc with a warning (VB_REQUIRE_SIGNING=1 makes that fatal).
# Run on macOS with both Rust targets installed:
#   rustup target add aarch64-apple-darwin x86_64-apple-darwin
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP="dist/Hail.app"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --locked --target "$target"
done

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/voice-browser" \
  target/aarch64-apple-darwin/release/voice-browser \
  target/x86_64-apple-darwin/release/voice-browser
sed "s/__VERSION__/$VERSION/g" packaging/Info.plist > "$APP/Contents/Info.plist"

# packaging/AppIcon.png is rendered from packaging/icon.svg by scripts/render-icon.sh.
ICONSET=$(mktemp -d)/AppIcon.iconset
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

scripts/sign.sh "$APP"
codesign --verify --deep --strict "$APP"
# The bundle folder's name isn't part of the signature, so the legacy copy stays valid; each zip is
# checked as it unpacks, the way the updater does.
LEGACY="$(mktemp -d)/Voice Browser.app"
ditto "$APP" "$LEGACY"
rm -f dist/Hail-macOS.zip dist/Voice-Browser-macOS.zip
ditto -c -k --keepParent "$APP" dist/Hail-macOS.zip
ditto -c -k --keepParent "$LEGACY" dist/Voice-Browser-macOS.zip
rm -rf "$(dirname "$LEGACY")"
for zip in "Hail-macOS.zip:Hail.app" "Voice-Browser-macOS.zip:Voice Browser.app"; do
  CHECK=$(mktemp -d)
  ditto -x -k "dist/${zip%%:*}" "$CHECK"
  codesign --verify --deep --strict "$CHECK/${zip#*:}"
  rm -rf "$CHECK"
done
echo "built $APP ($(du -sh "$APP" | cut -f1)), dist/Hail-macOS.zip and dist/Voice-Browser-macOS.zip"
