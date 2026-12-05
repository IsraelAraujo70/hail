#!/usr/bin/env bash
# Builds a universal (Apple silicon + Intel) "Voice Browser.app" into dist/ and zips it.
# Signed with the "Voice Browser Release" identity so macOS permissions (microphone, Keychain) and
# the auto-updater survive updates: VB_SIGNING_KEYCHAIN in CI, else the dedicated local keychain
# (see README "Release signing"), else ad-hoc with a warning (VB_REQUIRE_SIGNING=1 makes that fatal).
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

# Drawn by scripts/make-icon.py; 16 and 32 px use the solid pointer, which stays legible that small.
ICONSET=$(mktemp -d)/AppIcon.iconset
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  for scale in 1 2; do
    px=$((size * scale))
    src=packaging/AppIcon.png
    [ $px -le 32 ] && src=packaging/AppIcon-small.png
    suffix=$([ $scale = 2 ] && echo @2x || true)
    sips -z $px $px "$src" --out "$ICONSET/icon_${size}x${size}${suffix}.png" >/dev/null
  done
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

scripts/sign.sh "$APP"
codesign --verify --deep --strict "$APP"
(cd dist && rm -f Voice-Browser-macOS.zip && ditto -c -k --keepParent "Voice Browser.app" Voice-Browser-macOS.zip)
echo "built $APP ($(du -sh "$APP" | cut -f1)) and dist/Voice-Browser-macOS.zip"
