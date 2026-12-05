#!/usr/bin/env bash
# Replays recorded stock-entry sessions against examples/stock-entry and checks what got saved.
# Usage: scripts/e2e-stock.sh <voice-browser binary>   (needs OPENROUTER_API_KEY)
#   stock          one field per sentence, asking when a code is ambiguous
#   stock-oneshot  a whole record per sentence, ending in "next"
set -euo pipefail
cd "$(dirname "$0")/.."
bin=$1
entries=examples/stock-entry/entries.jsonl

run() {
  local session=$1 want=$2
  echo "== $session"
  rm -f "$entries"
  local port
  port=$(python3 -c "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])")
  python3 examples/stock-entry/server.py "$port" > "/tmp/stock-server-$session.log" 2>&1 &
  local server=$!
  sleep 1
  "$bin" --url "http://127.0.0.1:$port/" --simulate tests/fixtures/"$session"/*.wav 2>&1 | grep -E '^\[' || true
  kill "$server" 2>/dev/null || true
  python3 - "$entries" "$want" <<'PY'
import json, sys
want = [tuple(row) for row in json.loads(sys.argv[2])]
try:
    rows = [json.loads(l) for l in open(sys.argv[1])]
except FileNotFoundError:
    rows = []
got = [(r["title"], r["issue"], float(r["grade"]), float(r["price"])) for r in rows]
print("saved:", got)
sys.exit(0 if got == want else f"expected {want}")
PY
}

run stock '[["FAN2","12",9.8,25.0],["FAN3","42",9.4,18.5],["ASM1","300",6.5,1200.0]]'
run stock-oneshot '[["FAN3","42",9.4,18.5],["FAN2","12",9.8,25.0],["ASM1","300",6.5,1200.0]]'
