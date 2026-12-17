#!/usr/bin/env bash
# Pure fail-closed selector used by merge-queue-delta.sh and deterministic tests.
set -euo pipefail
root=${AFFECTED_TESTS_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}
full() { echo 'mode=full'; }
[[ $# == 4 ]] || { full; exit 0; }
[[ $1 == 1 && $2 == true && $3 == success && -f $4 ]] || { full; exit 0; }
manifest=$4
jq -e --arg tree "$EXPECTED_TREE" '.schema == 1 and .tree == $tree and (.binaries | type == "array") and all(.binaries[]; type == "string" and test("^(lib|axl|[A-Za-z0-9_-]+)$"))' "$manifest" >/dev/null 2>&1 || { full; exit 0; }
all_bins=(lib axl)
for f in "$root"/tests/*.rs "$root"/tests/*/main.rs; do
  [[ -e $f ]] || continue
  case $f in
    */main.rs) f=${f%/main.rs} ;;
    *) f=${f%.rs} ;;
  esac
  all_bins+=("${f##*/}")
done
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
