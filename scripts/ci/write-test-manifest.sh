#!/usr/bin/env bash
# Emit binaries whose complete queue test coverage passed in this PR run.
set -euo pipefail
[[ $# == 4 ]] || { echo "usage: $0 TREE TESTS PG FILTER" >&2; exit 2; }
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
if [[ $filter == all\(\) ]]; then
  for f in "$root"/tests/*.rs "$root"/tests/*/main.rs; do
    [[ -e $f ]] || continue
    case $f in */main.rs) f=${f%/main.rs} ;; *) f=${f%.rs} ;; esac
    binaries+=("${f##*/}")
  done
else
  selected=()
  if [[ $tests == all ]]; then
    for f in "$root"/tests/*.rs "$root"/tests/*/main.rs; do
      [[ -e $f ]] || continue
      case $f in */main.rs) f=${f%/main.rs} ;; *) f=${f%.rs} ;; esac
      selected+=("${f##*/}")
    done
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
