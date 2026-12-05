#!/usr/bin/env bash
# Cargo runner on macOS: signs the binary with the release identity before running it, so the
# Keychain and microphone permissions don't ask again after every rebuild.
set -euo pipefail
"$(dirname "$0")/sign.sh" "$1" >/dev/null 2>&1 || true
exec "$@"
