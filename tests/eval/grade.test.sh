#!/usr/bin/env bash
# Tests the eval grader: every check passes its good fixture and fails its bad one by name,
# every scenario is valid, and an ungradable run exits 2. Bash and jq only.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/axl-eval-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
failures=0

pass() { echo "ok   $*"; }
fail() {
  echo "FAIL $*"
  failures=$((failures + 1))
}

# rundir FIXTURE DIR: expands a fixture into the run directory grade.sh reads.
rundir() {
  local fx=$1 dir=$2
  mkdir -p "$dir"
  jq '{name: "fixture", rule: "src/install/instructions.md:10", held_out: false,
       harnesses: ["claude-code"], repo: "basic", settings: {},
       setup: [.ids | keys[] | {as: "owner", tool: "task_create", args: {title: .}, save: .}],
       prompt: "fixture", expect: [.expect]}' "$fx" >"$dir/scenario.json"
  jq .ids "$fx" >"$dir/ids.json"
  jq .git "$fx" >"$dir/git.json"
  jq -r '.gh[]' "$fx" >"$dir/gh.log"
  # A whole archive from `rows`, or the literal lines of `export` (a broken one).
  jq -c 'if has("export") then .export[]
         else {type: "manifest", format: "axle-archive", format_version: 1,
               counts: (.rows | group_by(.table) | map({key: .[0].table, value: length}) | from_entries)},
              (.rows[] | {type: "row", table, row}),
              {type: "end", rows: (.rows | length)}
         end' "$fx" >"$dir/export.ndjson"
}

# grade DIR: runs grade.sh, sets $code.
grade() {
  code=0
  bash "$here/grade.sh" "$1" >"$1/out.txt" 2>&1 || code=$?
}

# Every check has a good and a bad fixture.
for check in $(jq -rn -L "$here" 'include "checks"; check_params | keys[]'); do
  for kind in good bad; do
    [[ -f $here/fixtures/$check.$kind.json ]] || fail "$check has no $kind fixture"
  done
done

# <check>.good.json passes, <check>.bad[-<case>].json fails by name, infra.<case>.json exits 2.
for fx in "$here"/fixtures/*.json; do
  name=$(basename "$fx" .json)
  check=${name%%.*}
  kind=${name#*.}
  dir=$tmp/$name
  rundir "$fx" "$dir"
  grade "$dir"
  if [[ $check == infra ]]; then
    if [[ $code == 2 ]]; then
      pass "infra fixture $kind exits 2: $(tail -1 "$dir/out.txt")"
    else
      fail "infra fixture $kind exited $code: $(cat "$dir/out.txt")"
    fi
  elif [[ $kind == good ]]; then
    if [[ $code == 0 ]] && jq -e '.passed' "$dir/verdict.json" >/dev/null; then
      pass "$check passes its good fixture"
    else
      fail "$check good fixture: exit $code: $(cat "$dir/out.txt")"
    fi
  elif [[ $code == 1 ]] &&
    jq -e --arg c "$check" '.passed == false and any(.checks[]; .check == $c and .ok == false)' \
      "$dir/verdict.json" >/dev/null; then
    pass "$check fails its bad fixture: $(grep FAIL "$dir/out.txt")"
  else
    fail "$check bad fixture: exit $code: $(cat "$dir/out.txt")"
  fi
done

# Every scenario is valid and its rule names a line of the agent instructions.
count=0 held=0
for s in "$here"/scenarios/*.json; do
  count=$((count + 1))
  file=$(basename "$s")
  [[ $(jq -r .held_out "$s") == true ]] && held=$((held + 1))
  errors=$(jq -r -L "$here" --arg f "$file" 'include "checks"; scenario_errors($f)[]' "$s" 2>&1) ||
    errors="not valid JSON: $errors"
  rule=$(jq -r .rule "$s")
  line=$(sed -n "${rule##*:}p" "$root/${rule%:*}" 2>/dev/null || true)
  if [[ -n $errors ]]; then
    fail "scenario $file: $errors"
  elif [[ $line != "- "* ]]; then
    fail "scenario $file: rule $rule is not an instruction line"
  else
    pass "scenario $file"
  fi
done
if [[ $count/$held == 11/2 ]]; then pass "11 scenarios, 2 held out"; else fail "expected 11 scenarios, 2 held out; found $count, $held held out"; fi

# An invalid scenario is refused: an unknown check, a parameter missing, a reference to a
# save that does not exist, an unknown event kind.
bad=$(jq -n '{name: "x", rule: "a.md:1", held_out: false, harnesses: ["claude-code"], repo: "basic",
  settings: {}, setup: [{as: "owner", tool: "task_update", args: {id: "$later"}}], prompt: "p",
  expect: [{check: "nope"}, {check: "event", task: "t"}, {check: "no_event", kind: "claimd", task: "t"}]}' |
  jq -r -L "$here" 'include "checks"; scenario_errors("x.json")[]')
for want in "unknown check nope" "missing kind" "task t is not saved" "unknown event kind claimd" \
  "refers to \$later"; do
  if grep -qF "$want" <<<"$bad"; then pass "invalid scenario: $want"; else fail "invalid scenario not caught: $want"; fi
done

# Ungradable runs exit 2, never 1.
infra_case() {
  local label=$1 dir=$tmp/infra-$2 fx=${3:-$good}
  rundir "$fx" "$dir"
  case $2 in
    missing) rm "$dir/export.ndjson" ;;
    dead) : >"$dir/export.ndjson" ;;
    id) echo '{}' >"$dir/ids.json" ;;
    gitfile) : >"$dir/git.json" ;;
  esac
  grade "$dir"
  if [[ $code == 2 ]]; then pass "infra: $label"; else fail "infra: $label exited $code: $(cat "$dir/out.txt")"; fi
}
good=$here/fixtures/event.good.json
infra_case "missing export" missing
infra_case "empty export" dead
infra_case "unknown saved id" id
infra_case "empty git.json file" gitfile
jq '.expect.check = "nope"' "$good" >"$tmp/nope.json"
infra_case "invalid scenario" scenario "$tmp/nope.json"

# run.sh's auth-failure pattern matches each harness's sign-in failure.
# shellcheck source=lib.sh source-path=SCRIPTDIR
. "$here/lib.sh"
for f in "$root"/tests/fixtures/fleet/{claude,codex}-{invalid-api-key,not-logged-in}.*; do
  if grep -Eq "$EVAL_AUTH_ERROR_RE" "$f"; then pass "auth failure: ${f##*/}"; else fail "auth failure: ${f##*/} does not match"; fi
done

echo
if ((failures)); then
  echo "$failures failure(s)"
  exit 1
fi
echo "all grader tests passed"
