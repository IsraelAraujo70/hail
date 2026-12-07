#!/usr/bin/env bash
# Easy CLI runner for rune-bombadil (self-tests + autonomous Hail UI exploration).
#
# Examples:
#   ./scripts/bombadil.sh                      # Default run (self-tests + main window + Settings)
#   ./scripts/bombadil.sh --stress             # Heavy exploration (25 seeds x 80 steps)
#   ./scripts/bombadil.sh --seed 7             # Replay one exact counterexample seed
#   ./scripts/bombadil.sh --seeds 40 --steps 120
#   ./scripts/bombadil.sh --main               # Explore only Hail's main window
#   ./scripts/bombadil.sh --settings           # Explore only Hail's Settings window
#   ./scripts/bombadil.sh --self-test          # Run only rune-bombadil crate self-tests + clippy
#   ./scripts/bombadil.sh --audit              # Run full UI audit (i18n + bombadil + unit tests + PNGs)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TOOLCHAIN="1.99.1"
MODE="all"
SEED=""
SEEDS=""
STEPS=""
NOCAPTURE=0

usage() {
  sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --stress)
      SEEDS="${SEEDS:-25}"
      STEPS="${STEPS:-80}"
      shift
      ;;
    --seed)
      SEED="${2:?--seed requires an integer}"
      NOCAPTURE=1
      shift 2
      ;;
    --seeds)
      SEEDS="${2:?--seeds requires an integer}"
      shift 2
      ;;
    --steps)
      STEPS="${2:?--steps requires an integer}"
      shift 2
      ;;
    --main)
      MODE="main"
      shift
      ;;
    --settings)
      MODE="settings"
      shift
      ;;
    --self-test)
      MODE="self"
      shift
      ;;
    --audit)
      exec "$ROOT/scripts/ui-audit.sh" "${2:-/tmp/hail-ui-audit}"
      ;;
    --nocapture|-v)
      NOCAPTURE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

ENV_ARGS=()
[[ -n "$SEED" ]] && ENV_ARGS+=("BOMBADIL_SEED=$SEED")
[[ -n "$SEEDS" ]] && ENV_ARGS+=("BOMBADIL_SEEDS=$SEEDS")
[[ -n "$STEPS" ]] && ENV_ARGS+=("BOMBADIL_STEPS=$STEPS")

EXTRA_TEST_ARGS=()
[[ "$NOCAPTURE" -eq 1 ]] && EXTRA_TEST_ARGS+=("--nocapture")

run_cargo() {
  if [[ ${#ENV_ARGS[@]} -gt 0 ]]; then
    env "${ENV_ARGS[@]}" rustup run "$TOOLCHAIN" cargo "$@"
  else
    rustup run "$TOOLCHAIN" cargo "$@"
  fi
}

case "$MODE" in
  self)
    echo "==> rune-bombadil clippy"
    run_cargo clippy -p rune-bombadil --all-targets -- -D warnings
    echo "==> rune-bombadil self-tests"
    run_cargo test -p rune-bombadil -- "${EXTRA_TEST_ARGS[@]}"
    ;;
  main)
    echo "==> Bombadil exploring Hail main window"
    run_cargo test --bin voice-browser bombadil_explores_hail_main_window -- "${EXTRA_TEST_ARGS[@]}"
    ;;
  settings)
    echo "==> Bombadil exploring Hail Settings window"
    run_cargo test --bin voice-browser bombadil_explores_hail_settings_window -- "${EXTRA_TEST_ARGS[@]}"
    ;;
  all)
    echo "==> 1/2 rune-bombadil self-tests"
    run_cargo test -p rune-bombadil
    echo "==> 2/2 Bombadil exploring Hail (main window + all 10 Settings panes)"
    run_cargo test --bin voice-browser bombadil_explores -- "${EXTRA_TEST_ARGS[@]}"
    ;;
esac
