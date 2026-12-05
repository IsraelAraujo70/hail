#!/usr/bin/env bash
# Renders packaging/icon.svg (the app icon, "Rumo") to packaging/AppIcon.png at 1024 px with a transparent
# background; scripts/bundle-macos.sh builds AppIcon.icns from that PNG. Uses headless Google Chrome
# (CHROME overrides the path), because Quick Look's renderer fills the corners white.
set -euo pipefail
cd "$(dirname "$0")/.."
chrome=${CHROME:-"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$chrome" --headless=new --disable-gpu --hide-scrollbars --no-first-run --user-data-dir="$tmp/profile" \
  --default-background-color=00000000 --force-device-scale-factor=1 --window-size=1024,1024 \
  --screenshot="$tmp/icon.png" "file://$PWD/packaging/icon.svg" >/dev/null 2>&1
cp "$tmp/icon.png" packaging/AppIcon.png
echo "wrote packaging/AppIcon.png"
