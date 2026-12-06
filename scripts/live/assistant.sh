#!/usr/bin/env bash
# A recorded voice run (--simulate with tests/fixtures) with the assistant panel open. It talks to
# OpenRouter, so it needs OPENROUTER_API_KEY.
source "$(dirname "$0")/lib.sh"
: "${WAVS:?folder with the voice fixtures}"
[ -n "${OPENROUTER_API_KEY:-}" ] || fail "OPENROUTER_API_KEY isn't set; the assistant can't hear the fixtures without it"
live_start '{"panel": true}'
live_launch --simulate "$WAVS/1-open-wikipedia.wav" "$WAVS/2-scroll-down.wav" "$WAVS/3-what-is-this-page.wav"
# The simulation paces itself like speech and quits when the last command is done.
for i in $(seq 1 40); do
  sleep 3
  kill -0 "$PID" 2> /dev/null || break
  shot "t$((i * 3))s"
done
heard=$(grep -c '^\[agent\] "' "$OUT/app.log" || true)
say "the assistant heard $heard of 3 commands"
[ "$heard" -ge 3 ] || fail "expected 3 [agent] lines in app.log, got $heard"
say "assistant ok"
