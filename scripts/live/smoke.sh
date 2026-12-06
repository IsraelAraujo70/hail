#!/usr/bin/env bash
# Launches Hail and opens example.com from the command line.
source "$(dirname "$0")/lib.sh"
live_start '{}'
live_launch_idle --url https://example.com
wait_for "Example Domain" 45
sleep 2
shot "example-com"
say "smoke ok: example.com is open"
