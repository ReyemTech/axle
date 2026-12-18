#!/usr/bin/env bash
# Emit the unit test binaries and integration test units (scripts/ci/test-units.sh) whose
# complete queue test coverage passed in this PR run. UNITS is affected-tests.sh's `units`.
set -euo pipefail
[[ $# == 4 ]] || { echo "usage: $0 TREE UNITS PG FILTER" >&2; exit 2; }
tree=$1
tests=$2
pg=$3
filter=$4
[[ $pg == true || $pg == false ]] || exit 2
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}
# Library PG tests are feature-gated too, so a SQLite-only run cannot attest the lib
# binary as complete queue coverage.
binaries=(axl)
[[ $pg == true ]] && binaries+=(lib)
all_units=()
while read -r unit _; do all_units+=("$unit"); done < <(AFFECTED_TESTS_ROOT=$root "$(dirname "${BASH_SOURCE[0]}")/test-units.sh")
if [[ $filter == all\(\) ]]; then
  binaries+=("${all_units[@]}")
else
  selected=()
  if [[ $tests == all ]]; then
    selected=("${all_units[@]}")
  else
    read -r -a selected <<<"$tests"
  fi
  for name in "${selected[@]}"; do
    [[ $filter == all\(\) || $pg == true || $name != pg_* ]] || continue
    [[ $pg == true ]] || {
      sources=("$root/tests/$name.rs")
      [[ -d $root/tests/$name ]] && sources=("$root/tests/$name"/*.rs)
      if grep -Eq '(store|backend|pg_scope)_matrix(_raw)?!|pg_storage_matrix!|::postgres|postgres::|feature[[:space:]]*=[[:space:]]*"pg-tests"' "${sources[@]}" 2>/dev/null; then
        continue
      fi
    }
    [[ $filter == all\(\) || ( $name != leader_lease && $name != idle_polls ) ]] || continue
    binaries+=("$name")
  done
fi
printf '%s\n' "${binaries[@]}" | sort -u | jq -Rsc --arg tree "$tree" '{schema:1,tree:$tree,binaries:(split("\n")|map(select(length>0)))}'
