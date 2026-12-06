#!/usr/bin/env bash
# Side layout: drags the sidebar's edge and checks the width it saved.
source "$(dirname "$0")/lib.sh"
live_start '{"layout": "side", "sidebar": true}'
live_launch_idle --url https://example.com
wait_for "Sidebar width"
shot "before-drag"
read -r x y w h <<< "$(ui find "$PID" "Sidebar width")"
cx=$((x + w / 2)) cy=$((y + h / 2))
say "the edge is at $cx,$cy; dragging 90 points right"
ui drag "$cx" "$cy" $((cx + 90)) "$cy"
sleep 2
shot "dragged-wider"
ui drag $((cx + 90)) "$cy" $((cx - 40)) "$cy"
sleep 2
shot "dragged-narrower"
width=$(python3 -c "import json, sys; print(json.load(open(sys.argv[1]))['sidebar_width'])" "$CONFIG_DIR/config.json")
say "saved sidebar_width: $width (the default is 252)"
python3 -c "import sys; sys.exit(0 if abs(float(sys.argv[1]) - 212) < 8 else 1)" "$width" || fail "expected about 212 after +90 then -130, got $width"
say "sidebar ok"
