#!/usr/bin/env bash
# grade.sh RUN_DIR: grades one eval run against its scenario's checks (tests/eval/README.md)
# and writes RUN_DIR/verdict.json.
#
# Exit status: 0 every check passed, 1 a check failed (the agent broke a rule), 2 the run
# cannot be graded (a missing or malformed input, an invalid scenario): infrastructure, not
# a finding. Plain bash 3.2 and jq; no network, no model calls.
set -euo pipefail

EVAL_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

infra() {
  echo "grade: $*" >&2
  exit 2
}

[[ $# -eq 1 ]] || infra "usage: grade.sh RUN_DIR"
run=$1
command -v jq >/dev/null 2>&1 || infra "jq is not installed"
for f in scenario.json ids.json export.ndjson git.json; do
  [[ -f $run/$f ]] || infra "$run/$f is missing"
done
gh_log=$run/gh.log
[[ -f $gh_log ]] || gh_log=/dev/null

errors=$(jq -r -L "$EVAL_ROOT" 'include "checks"; scenario_errors(null)[]' "$run/scenario.json") ||
  infra "$run/scenario.json is not valid JSON"
[[ -z $errors ]] || infra "invalid scenario: $errors"

# A partial export (a dead server, a cut-off stream) or git snapshot would read as the
# agent's doing: refuse to grade it.
errors=$(jq -r -s -L "$EVAL_ROOT" 'include "checks"; export_errors[]' "$run/export.ndjson" 2>&1) ||
  infra "$run/export.ndjson is not valid JSON lines"
[[ -z $errors ]] || infra "incomplete export: $errors"
errors=$(jq -r -s -L "$EVAL_ROOT" 'include "checks";
  if length == 1 then .[0] | git_errors[] else "it must hold one JSON value" end' "$run/git.json" 2>&1) ||
  infra "$run/git.json is not valid JSON"
[[ -z $errors ]] || infra "invalid git snapshot: $errors"

verdict=$(jq -n -L "$EVAL_ROOT" \
  --slurpfile scenario "$run/scenario.json" \
  --slurpfile ids "$run/ids.json" \
  --slurpfile export "$run/export.ndjson" \
  --slurpfile git "$run/git.json" \
  --rawfile gh "$gh_log" \
  'include "checks";
   {rows: ([$export[] | select(.type == "row")] | group_by(.table)
             | map({key: .[0].table, value: map(.row)}) | from_entries),
    ids: $ids[0], git: $git[0], gh: ($gh | split("\n") | map(select(. != "")))} as $d
   | [$scenario[0].expect[] as $c | run_check($c; $d)] as $checks
   | {scenario: $scenario[0].name, passed: all($checks[]; .ok), checks: $checks}') ||
  infra "could not grade $run"

printf '%s\n' "$verdict" >"$run/verdict.json"
jq -r '.checks[] | "\(if .ok then "ok  " else "FAIL" end) \(.check): \(.detail)"' <<<"$verdict"
jq -e .passed <<<"$verdict" >/dev/null || exit 1
