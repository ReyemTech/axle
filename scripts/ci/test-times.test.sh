#!/usr/bin/env bash
# Test for scripts/ci/test-times.sh against a small JUnit fixture. Runs in CI (the
# `changes` job).
#
#   bash scripts/ci/test-times.test.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
script="$here/test-times.sh"
fixture="$here/fixtures/test-times"
failures=0

check() { # NAME EXPECTED-LINE OUTPUT
  if grep -qxF -- "$2" <<<"$3"; then
    echo "ok   $1"
  else
    echo "FAIL $1: no line '$2' in:" >&2
    echo "$3" >&2
    failures=$((failures + 1))
  fi
}

out=$(bash "$script" "$fixture")
check "total" "total: 10.8 s over 6 tests in 1 file(s)" "$out"
check "binary ui" "         7.0 s       3  axle-mcp::ui" "$out"
check "binary store" "         3.2 s       2  axle-mcp::store" "$out"
check "binary lib" "         0.5 s       1  axle-mcp" "$out"
check "unit board" "         5.0 s       2  board" "$out"
check "backend postgres" "         5.0 s       2  postgres" "$out"
check "backend sqlite" "         1.2 s       2  sqlite" "$out"
check "backend neither" "         4.5 s       2  neither" "$out"

# The slowest list runs longest first.
slowest=$(sed -n '/^slowest/,$p' <<<"$out" | awk 'NR > 1 { print $NF }' | paste -sd' ' -)
want="board::renders_columns store_tasks::claim::postgres tasks::detail::postgres board::live_updates::sqlite bridge::tests::parses store_tasks::claim::sqlite"
if [[ "$slowest" == "$want" ]]; then echo "ok   slowest order"; else
  echo "FAIL slowest order: got '$slowest'" >&2; failures=$((failures + 1)); fi

# A file argument works the same as its directory.
check "file arg" "total: 10.8 s over 6 tests in 1 file(s)" "$(bash "$script" "$fixture/junit.xml")"

if bash "$script" --max-total 10 "$fixture" >/dev/null 2>&1; then
  echo "FAIL --max-total 10 should fail over 10.8 s" >&2; failures=$((failures + 1))
else echo "ok   --max-total above fails"; fi
if bash "$script" --max-total 11 "$fixture" >/dev/null 2>&1; then
  echo "ok   --max-total below passes"
else echo "FAIL --max-total 11 should pass under 10.8 s" >&2; failures=$((failures + 1)); fi

if ((failures)); then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "all test-times checks passed"
