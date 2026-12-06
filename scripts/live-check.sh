#!/usr/bin/env bash
# Runs a live-check scenario on a GitHub macOS runner and downloads what it recorded.
# Usage: scripts/live-check.sh <smoke|sidebar|settings|assistant|url> [ref]   (ref defaults to main)
# Needs the gh CLI, logged in to this repo. Prints the run link and the downloaded files.
# LIVE_CHECK_RUN=<run id> skips the dispatch and just watches and downloads that run.
set -euo pipefail
scenario=${1:?usage: scripts/live-check.sh <smoke|sidebar|settings|assistant|url> [ref]}
ref=${2:-main}
workflow=live-check.yml
if [ -z "${LIVE_CHECK_RUN:-}" ]; then
  # The workflow file itself comes from the branch you are on if it exists there, else from main.
  branch=${LIVE_CHECK_WORKFLOW_REF:-$(git rev-parse --abbrev-ref HEAD)}
  git ls-remote --exit-code --heads origin "$branch" > /dev/null 2>&1 || branch=main

  started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  gh workflow run "$workflow" --ref "$branch" -f "ref=$ref" -f "scenario=$scenario"
  # The new run takes a moment to appear; take the first one created after the dispatch.
  run=
  for _ in $(seq 1 30); do
    run=$(gh run list --workflow "$workflow" --event workflow_dispatch --branch "$branch" --created ">=$started" --json databaseId --jq '.[-1].databaseId // empty' 2> /dev/null || true)
    [ -n "$run" ] && break
    sleep 2
  done
  [ -n "$run" ] || { echo "the dispatched run never showed up" >&2; exit 1; }
else
  run=$LIVE_CHECK_RUN
fi
echo "run: $(gh run view "$run" --json url --jq .url)"

status=0
gh run watch "$run" --exit-status > /dev/null || status=$?

dir=$(mktemp -d "${TMPDIR:-/tmp}/live-check-$scenario-XXXXXX")
if gh run download "$run" --name "live-$scenario" --dir "$dir"; then
  echo "downloaded to $dir:"
  find "$dir" -type f | sort
else
  echo "no artifact to download (the run may have failed before it recorded anything)" >&2
fi
[ "$status" -eq 0 ] && echo "scenario $scenario passed" || echo "scenario $scenario FAILED" >&2
exit "$status"
