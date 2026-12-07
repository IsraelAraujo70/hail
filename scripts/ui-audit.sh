#!/usr/bin/env bash
# Runs Hail's full UI verification suite: i18n catalog audit, Rust layout/resize/interaction
# invariants (all 10 Settings panes, tab groups, favicons, address bar, sidebar/panel resize),
# and renders headless Rune PNG snapshots for visual inspection.
#
# Usage: scripts/ui-audit.sh [output-dir]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-/tmp/hail-ui-audit}"
mkdir -p "$OUT"

cd "$ROOT"

echo "==> 1/4 i18n catalog audit"
python3 scripts/i18n-audit.py

echo "==> 2/4 rune-bombadil self-tests"
rustup run 1.99.1 cargo test -p rune-bombadil

echo "==> 3/4 Rust unit + UI invariant + Bombadil explorer tests"
rustup run 1.99.1 cargo test --bin voice-browser

echo "==> 4/4 Headless Rune scene snapshots -> $OUT"
rustup run 1.99.1 cargo build --bin voice-browser
BIN="$ROOT/target/debug/voice-browser"

SCENES=(
  "tabs"
  "downloading"
  "groups-top"
  "groups-side"
  "groups-rail"
  "side-panel"
  "sidebar-resized"
  "panel-resized"
  "personas-sidebar"
)

for scene in "${SCENES[@]}"; do
  "$BIN" --rune --snap "$OUT/$scene.png" --scene "$scene"
done

echo "UI audit passed. Snapshots written to $OUT:"
ls -lh "$OUT"/*.png
