#!/usr/bin/env bash
# Regression for a failed install dry run. Needs helm and yq.
set -euo pipefail

helm() {
  if [[ "$1" == install ]]; then
    printf '%s\n' 'Error: simulated Helm dry-run failure' >&2
    return 42
  fi
  command helm "$@"
}
export -f helm

status=0
diagnostics="$(bash "$(dirname "$0")/helm.sh" 2>&1 >/dev/null)" || status=$?
if [[ "$status" != 42 || "$diagnostics" != *'Error: simulated Helm dry-run failure'* ||
      "$diagnostics" == *'none mode warning missing'* ]]; then
  printf 'Expected Helm diagnostics and exit status 42, got status %s:\n%s\n' "$status" "$diagnostics" >&2
  exit 1
fi
