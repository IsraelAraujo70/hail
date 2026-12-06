#!/bin/bash
# An install from before the rename runs as "Voice Browser.app". Hail must keep that bundle where it
# is while it runs (a running app whose bundle moved drops out of a restarted Dock and ⌘Tab, issue
# #26) and take the name "Hail.app" as it quits. Usage: scripts/e2e-rename.sh dist/Hail.app
set -u
dir=$(mktemp -d)
legacy="$dir/Voice Browser.app"
ditto "$1" "$legacy"
# The microphone prompt would hold the window's startup (where the old code renamed) on a fresh Mac.
tcc="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
sqlite3 "$tcc" "INSERT OR REPLACE INTO access (service,client,client_type,auth_value,auth_reason,auth_version,indirect_object_identifier,flags,last_modified) VALUES('kTCCServiceMicrophone','dev.voicebrowser.app',0,2,3,1,'UNUSED',0,CAST(strftime('%s','now') AS INTEGER));" || echo "could not grant the microphone"
fail() { echo "FAIL: $1"; ls -a "$dir"; pkill -f "$dir/" || true; exit 1; }

open "$legacy"
for _ in $(seq 1 20); do pgrep -f "$legacy/Contents/MacOS/voice-browser" >/dev/null && break; sleep 1; done
pgrep -f "$legacy/Contents/MacOS/voice-browser" >/dev/null || fail "Hail didn't start"
# Well past the 8 s after which the old code renamed the running bundle.
sleep 25
[ -d "$legacy" ] && [ ! -e "$dir/Hail.app" ] || fail "the running app's bundle was renamed"
echo "still Voice Browser.app after 25 s of running"

osascript -e "tell application \"$legacy\" to quit"
for _ in $(seq 1 20); do pgrep -f "$dir/" >/dev/null || break; sleep 1; done
pgrep -f "$dir/" >/dev/null && fail "Hail didn't quit"
[ -d "$dir/Hail.app" ] && [ ! -e "$legacy" ] || fail "the bundle wasn't renamed when Hail quit"
echo "renamed to Hail.app as it quit"
rm -rf "$dir"
