#!/usr/bin/env bash
# `open -a Hail <url>`: hands a link to the running app the way a click in another app does.
source "$(dirname "$0")/lib.sh"
live_start '{}'
live_launch_idle
shot "start-page"
open -a "$APP" https://example.com
wait_for "Example Domain" 45
sleep 2
shot "example-com"
say "url ok: the link opened in the running Hail"
