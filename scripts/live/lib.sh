#!/usr/bin/env bash
# Shared by the scenarios in scripts/live/: an isolated launch of a bundled Hail on a macOS runner,
# with a screen recording, screenshots and the app's log written to $OUT.
#   APP   path to Hail.app          OUT       folder for the recording, shots and logs
#   WAVS  folder of voice fixtures  OPENROUTER_API_KEY  only the assistant scenario needs it
# A runner has no microphone permission, so every launch passes --simulate (it skips the mic and
# the Keychain). Never launch Hail here without it.
set -euo pipefail

: "${APP:?path to Hail.app}" "${OUT:?folder for the artifacts}"
APP=$(cd "$(dirname "$APP")" && pwd)/$(basename "$APP")
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BIN="$APP/Contents/MacOS/voice-browser"
HOME_DIR=$(mktemp -d)
CONFIG_DIR="$HOME_DIR/Library/Application Support/voice-browser"
SHOTS=0
REC=
PID=

say() { echo "[live] $*"; }
fail() { say "FAIL: $*"; shot "failed"; exit 1; }

# live_start '<json merged into config.json>': a fresh HOME, a config, a silent wav, the recording.
live_start() {
  mkdir -p "$CONFIG_DIR" "$OUT/shots"
  python3 - "$CONFIG_DIR/config.json" "${1:-{\}}" <<'PY'
import json, os, sys
config = {"language": "en", "auto_update": False, "speak": False, "theme": "light"}
config.update(json.loads(sys.argv[2]))
if os.environ.get("OPENROUTER_API_KEY"):
    config["providers"] = {"openrouter": {"key": os.environ["OPENROUTER_API_KEY"]}}
json.dump(config, open(sys.argv[1], "w"))
PY
  # Four minutes of silence at 16 kHz: --simulate keeps the app open for as long as the wav plays.
  python3 -c "import wave; w = wave.open('$HOME_DIR/silence.wav', 'wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000); w.writeframes(bytes(2 * 16000 * 240)); w.close()"
  swiftc -O "$HERE/ui.swift" -o "$HOME_DIR/ui" 2> "$OUT/swiftc.log" || { cat "$OUT/swiftc.log"; fail "couldn't build the ui helper"; }
  trap live_stop EXIT
  "$HOME_DIR/ui" trusted || say "accessibility isn't granted to this process, finding elements will fail"
  # screencapture finishes the file when it reads a character (a SIGINT truncates it), so its stdin is
  # a pipe that live_stop writes to.
  mkfifo "$HOME_DIR/rec-stop"
  screencapture -v "$OUT/recording.mov" < "$HOME_DIR/rec-stop" > "$OUT/recording.log" 2>&1 &
  REC=$!
  exec 9> "$HOME_DIR/rec-stop"
  sleep 3
}

# live_launch <args…>: opens the app like Finder does, with this HOME and a throwaway Keychain item.
live_launch() {
  : > "$OUT/app.log"
  open -n -a "$APP" --env "HOME=$HOME_DIR" --env VOICE_BROWSER_BACKGROUND=1 \
    --env VOICE_BROWSER_VAULT_SERVICE=dev.voicebrowser.app.logins.livecheck \
    --stdout "$OUT/app.log" --stderr "$OUT/app.log" --args "$@"
  for _ in $(seq 1 30); do PID=$(pgrep -n -f "$BIN" || true); [ -n "$PID" ] && break; sleep 1; done
  [ -n "$PID" ] || fail "Hail didn't start"
  say "Hail is running (pid $PID)"
  sleep 4
  osascript -l JavaScript -e "ObjC.import('AppKit'); \$.NSRunningApplication.runningApplicationWithProcessIdentifier($PID).activateWithOptions(2)" > /dev/null || true
  sleep 1
}

# live_launch_idle <args…>: the usual launch, with the silent wav so nothing opens the microphone.
live_launch_idle() { live_launch "$@" --simulate "$HOME_DIR/silence.wav"; }

ui() { "$HOME_DIR/ui" "$@"; }

# shot <name>: a PNG of the whole screen.
shot() {
  SHOTS=$((SHOTS + 1))
  screencapture -x "$OUT/shots/$(printf %02d $SHOTS)-$1.png" 2> /dev/null || true
}

# wait_for <text> [seconds]: until an element with that text is in Hail's accessibility tree.
wait_for() {
  for _ in $(seq 1 "${2:-30}"); do ui find "$PID" "$1" > /dev/null 2>&1 && return 0; sleep 1; done
  ui tree "$PID" > "$OUT/tree.txt" 2>&1 || true
  fail "“$1” never showed up (the accessibility tree is in tree.txt)"
}

# click_on <text>: waits for it, then clicks it with the real pointer.
click_on() { wait_for "$1" "${2:-30}"; ui click "$PID" "$1" 2>&1 | tail -1; }

live_stop() {
  trap - EXIT
  [ -z "$PID" ] || ui tree "$PID" > "$OUT/tree.txt" 2>&1 || true
  if [ -n "$REC" ]; then
    echo x >&9 || true
    for _ in $(seq 1 30); do kill -0 "$REC" 2> /dev/null || break; sleep 1; done
    kill "$REC" 2> /dev/null || true
  fi
  [ -z "$PID" ] || kill "$PID" 2> /dev/null || true
  [ -s "$OUT/recording.mov" ] || say "no screen recording was written (see recording.log)"
}
