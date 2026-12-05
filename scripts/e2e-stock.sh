#!/usr/bin/env bash
# Replays the recorded stock-entry session against examples/stock-entry and checks what got saved.
# Usage: scripts/e2e-stock.sh <voice-browser binary>   (needs OPENROUTER_API_KEY)
set -euo pipefail
cd "$(dirname "$0")/.."
bin=$1
entries=examples/stock-entry/entries.jsonl
rm -f "$entries"
port=$(python3 -c "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])")
python3 examples/stock-entry/server.py "$port" > /tmp/stock-server.log 2>&1 &
server=$!
trap 'kill $server 2>/dev/null' EXIT
sleep 1
"$bin" --url "http://127.0.0.1:$port/" --simulate tests/fixtures/stock/*.wav 2>&1 | grep -E '^\[' || true
python3 - "$entries" <<'PY'
import json, sys
want = [("FAN2", "12", 9.8, 25.0), ("FAN3", "42", 9.4, 18.5), ("ASM1", "300", 6.5, 1200.0)]
try:
    rows = [json.loads(l) for l in open(sys.argv[1])]
except FileNotFoundError:
    rows = []
got = [(r["title"], r["issue"], float(r["grade"]), float(r["price"])) for r in rows]
print("saved:", got)
sys.exit(0 if got == want else f"expected {want}")
PY
