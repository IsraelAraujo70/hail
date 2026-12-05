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

ICONSET=$(mktemp -d)/AppIcon.iconset
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) packaging/AppIcon.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

IDENTITY="Voice Browser Release"
KEYCHAIN="${VB_SIGNING_KEYCHAIN:-}"
LOCAL_KEYCHAIN="$HOME/Library/Keychains/voice-browser-signing.keychain-db"
if [ -z "$KEYCHAIN" ] && [ -f "$LOCAL_KEYCHAIN" ] \
  && PW=$(security find-generic-password -a voice-browser -s voice-browser-signing-keychain -w 2>/dev/null) \
  && security unlock-keychain -p "$PW" "$LOCAL_KEYCHAIN"; then
  KEYCHAIN="$LOCAL_KEYCHAIN"
fi
unset PW
if [ -n "$KEYCHAIN" ]; then
  # codesign only finds a self-signed identity through the keychain search list, not --keychain alone.
  LISTED=()
  while IFS= read -r k; do LISTED+=("$(echo "$k" | tr -d '"' | sed 's/^ *//')"); done < <(security list-keychains -d user)
  case " ${LISTED[*]} " in *" $KEYCHAIN "*) ;; *)
    security list-keychains -d user -s "$KEYCHAIN" "${LISTED[@]}"
    trap 'security list-keychains -d user -s "${LISTED[@]}"' EXIT ;;
  esac
  codesign --force --deep --sign "$IDENTITY" --keychain "$KEYCHAIN" -i dev.voicebrowser.app "$APP"
else
  [ -z "${VB_REQUIRE_SIGNING:-}" ] || { echo "no signing identity available" >&2; exit 1; }
  echo "warning: no '$IDENTITY' identity found, signing ad-hoc: this build cannot auto-update" >&2
  codesign --force --deep --sign - -i dev.voicebrowser.app "$APP"
fi
codesign --verify --deep --strict "$APP"
(cd dist && rm -f Voice-Browser-macOS.zip && ditto -c -k --keepParent "Voice Browser.app" Voice-Browser-macOS.zip)
echo "built $APP ($(du -sh "$APP" | cut -f1)) and dist/Voice-Browser-macOS.zip"
