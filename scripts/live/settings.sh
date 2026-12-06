#!/usr/bin/env bash
# Clicks the gear, then every pane of Settings.
source "$(dirname "$0")/lib.sh"
live_start '{}'
live_launch_idle --url https://example.com
click_on "Settings (⌘,)"
wait_for "Appearance"
sleep 2
for pane in General Appearance Voice Assistant Memory Personas Passwords Websites Import Updates; do
  click_on "$pane"
  sleep 2
  shot "pane-$(echo "$pane" | tr A-Z a-z)"
done
say "settings ok: opened all ten panes"
