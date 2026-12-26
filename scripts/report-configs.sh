#!/usr/bin/env bash
# Say what became of every configuration a CI loop was meant to run.
#
#   report-configs.sh TITLE RESULTS CONFIG...
#
# RESULTS holds one "ok CONFIG" or "failed CONFIG" line per configuration the
# loop finished. A CONFIG with no such line was not reached (a timeout, an
# earlier step that failed, a killed runner) and is reported as NOT RUN, which
# fails this step like a failure does: a loop that stopped early must not read
# as one that passed. Run it from an `if: always()` step.
#
# Exit codes: 0 every configuration passed · 1 at least one failed or did not
# run · 2 nothing to report on.
set -euo pipefail

if [[ $# -lt 3 ]]; then
  echo "::error::report-configs.sh: no configuration named; nothing was checked"
  exit 2
fi
title="$1"
results="$2"
shift 2

bad=0
rows=""
for config in "$@"; do
  state=""
  if [[ -f "$results" ]]; then
    while read -r verdict name; do
      if [[ "$name" == "$config" ]]; then state="$verdict"; fi
    done < "$results"
  fi
  case "$state" in
    ok) row="ok       $config" ;;
    failed)
      row="FAILED   $config"
      echo "::error::$title: $config failed"
      bad=1
      ;;
    *)
      row="NOT RUN  $config"
      echo "::error::$title: $config was not run"
      bad=1
      ;;
  esac
  echo "$row"
  rows+="$row"$'\n'
done

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  # shellcheck disable=SC2016 # the backticks are a Markdown fence
  printf '### %s\n\n```text\n%s```\n' "$title" "$rows" >> "$GITHUB_STEP_SUMMARY"
fi
exit "$bad"
