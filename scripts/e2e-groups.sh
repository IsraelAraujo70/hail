#!/usr/bin/env bash
# Replays the recorded tab-group voice commands ("put this in Research" and "open my trip planning")
# using the sibling tests/fixtures/groups/tabs.json seed, and checks the assistant's log.
# Usage: scripts/e2e-groups.sh <voice-browser binary>   (needs OPENROUTER_API_KEY)
set -euo pipefail
cd "$(dirname "$0")/.."
bin=$1
log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$bin" --url https://example.com/ --simulate tests/fixtures/groups/*.wav 2>&1 | tee "$log" | grep -E '^\[' || true

grep -c '^\[agent\] "' "$log" | grep -qx 2
grep -qi 'group_tabs(' "$log"
grep -qi 'research' "$log"
grep -qi 'open_group(' "$log"
grep -qi 'trip planning' "$log"
! grep -qiE 'failed:|error:' "$log"
