#!/bin/bash
# An install from before the rename runs as "Voice Browser.app". Hail must keep that bundle where it
# is while it runs (a running app whose bundle moved drops out of a restarted Dock and ⌘Tab, issue
# #26) and take the name "Hail.app" as it quits. CI only (it grants the microphone in this user's
# TCC database). Usage: scripts/e2e-rename.sh dist/Hail.app
set -u
[ -n "${GITHUB_ACTIONS:-}" ] || { echo "CI only: it writes to this user's TCC database"; exit 1; }
dir=$(mktemp -d)
legacy="$dir/Voice Browser.app"
ditto "$1" "$legacy"
fail() { echo "FAIL: $1"; ls -a "$dir"; pkill -f "$dir/" || true; rm -rf "$dir"; exit 1; }
# The microphone prompt would hold the window's startup (where the old code renamed) on a fresh Mac.
tcc="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
sqlite3 "$tcc" "INSERT OR REPLACE INTO access (service,client,client_type,auth_value,auth_reason,auth_version,indirect_object_identifier,flags,last_modified) VALUES('kTCCServiceMicrophone','dev.voicebrowser.app',0,2,3,1,'UNUSED',0,CAST(strftime('%s','now') AS INTEGER));" \
  || fail "could not grant the microphone"

# -n: a new instance of this copy, even if another Hail (same bundle id) is running.
open -n "$legacy"
pid=
for _ in $(seq 1 20); do pid=$(pgrep -f "$legacy/Contents/MacOS/voice-browser") && break; sleep 1; done
[ -n "$pid" ] || fail "Hail didn't start"
# Well past the 8 s after which the old code renamed the running bundle.
sleep 25
kill -0 "$pid" 2>/dev/null || fail "Hail exited while running"
[ -d "$legacy" ] && [ ! -e "$dir/Hail.app" ] || fail "the running app's bundle was renamed"
echo "still Voice Browser.app after 25 s of running"

# A regular Quit (the Apple event ⌘Q and the Dock send), to this process only.
osascript -l JavaScript -e "ObjC.import('AppKit'); \$.NSRunningApplication.runningApplicationWithProcessIdentifier($pid).terminate" >/dev/null
for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
kill -0 "$pid" 2>/dev/null && fail "Hail didn't quit"
[ -d "$dir/Hail.app" ] && [ ! -e "$legacy" ] || fail "the bundle wasn't renamed when Hail quit"
echo "renamed to Hail.app as it quit"
rm -rf "$dir"
