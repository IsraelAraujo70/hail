#!/usr/bin/env bash
# scripts/sign.sh <app-or-binary>: signs with the "Voice Browser Release" identity, so macOS keeps the
# microphone permission and Keychain access across builds and updates. Uses VB_SIGNING_KEYCHAIN in CI,
# else the dedicated local keychain (see README "Release signing"), else ad-hoc with a warning
# (VB_REQUIRE_SIGNING=1 makes that fatal).
set -euo pipefail
APP=${1:?path to sign}
IDENTITY="Voice Browser Release"
KEYCHAIN="${VB_SIGNING_KEYCHAIN:-}"
LOCAL_KEYCHAIN="$HOME/Library/Keychains/voice-browser-signing.keychain-db"
if [ -z "$KEYCHAIN" ] && [ -f "$LOCAL_KEYCHAIN" ] \
  && PW=$(security find-generic-password -a voice-browser -s voice-browser-signing-keychain -w 2>/dev/null) \
  && security unlock-keychain -p "$PW" "$LOCAL_KEYCHAIN"; then
  KEYCHAIN="$LOCAL_KEYCHAIN"
fi
unset PW
if [ -n "$KEYCHAIN" ]; then
  # codesign only finds a self-signed identity through the keychain search list, not --keychain alone.
  LISTED=()
  while IFS= read -r k; do LISTED+=("$(echo "$k" | tr -d '"' | sed 's/^ *//')"); done < <(security list-keychains -d user)
  case " ${LISTED[*]} " in *" $KEYCHAIN "*) ;; *)
    security list-keychains -d user -s "$KEYCHAIN" "${LISTED[@]}"
    trap 'security list-keychains -d user -s "${LISTED[@]}"' EXIT ;;
  esac
  codesign --force --deep --sign "$IDENTITY" --keychain "$KEYCHAIN" -i dev.voicebrowser.app "$APP" 2>/dev/null
else
  [ -z "${VB_REQUIRE_SIGNING:-}" ] || { echo "no signing identity available" >&2; exit 1; }
  echo "warning: no '$IDENTITY' identity found, signing ad-hoc: this build cannot auto-update" >&2
  codesign --force --deep --sign - -i dev.voicebrowser.app "$APP"
fi
