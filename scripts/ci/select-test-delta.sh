#!/usr/bin/env bash
# Pure fail-closed selector used by merge-queue-delta.sh and deterministic tests.
set -euo pipefail
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}
full() { echo 'mode=full'; }
[[ $# == 4 ]] || { full; exit 0; }
[[ $1 == 1 && $2 == true && $3 == success && -f $4 ]] || { full; exit 0; }
manifest=$4
jq -e --arg tree "$EXPECTED_TREE" '.schema == 1 and .tree == $tree and (.binaries | type == "array") and all(.binaries[]; type == "string" and test("^(lib|axl|[A-Za-z0-9_-]+)$"))' "$manifest" >/dev/null 2>&1 || { full; exit 0; }
# The manifest's `binaries` are the unit test binaries `lib` and `axl` and the integration
# test units (scripts/ci/test-units.sh), which are named like the binaries they once were.
all_bins=(lib axl)
while read -r unit _; do all_bins+=("$unit"); done < <(AFFECTED_TESTS_ROOT=$root "$(dirname "${BASH_SOURCE[0]}")/test-units.sh")
mapfile -t all_bins < <(printf '%s\n' "${all_bins[@]}" | sort -u)
mapfile -t passed < <(jq -r '.binaries[]' "$manifest" | sort -u)
contains() {
  local wanted=$1 item
  shift
  for item in "$@"; do [[ $item == "$wanted" ]] && return 0; done
  return 1
}
for b in "${passed[@]}"; do contains "$b" "${all_bins[@]}" || { full; exit 0; }; done
remaining=()
for b in "${all_bins[@]}"; do contains "$b" "${passed[@]}" || remaining+=("$b"); done
printf 'mode=delta\nbinaries=%s\n' "${remaining[*]}"
