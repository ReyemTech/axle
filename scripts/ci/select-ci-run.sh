#!/usr/bin/env bash
# Print the newest successful CI run associated with both this head and exact PR number.
set -euo pipefail
[[ $# == 2 ]] || exit 2
sha=$1
pr=$2
jq -r --arg sha "$sha" --argjson pr "$pr" \
  '[.workflow_runs[] | select(.head_sha == $sha and .conclusion == "success" and
    any(.pull_requests[]?; .number == $pr))][0].id // empty'
